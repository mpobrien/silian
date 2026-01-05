use anyhow::{Context, Result};
use clap::Parser;
use crossterm::{
    cursor,
    event::{self, Event, KeyCode, KeyEvent, KeyModifiers},
    execute, queue,
    style::{Color, Print, ResetColor, SetBackgroundColor, SetForegroundColor},
    terminal::{self, ClearType},
};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Seek, SeekFrom};

/// Trait for navigating through seekable content
trait Seekable {
    /// Jump forward by N lines from current position
    fn jump_forward(&mut self, lines: usize) -> Result<()>;

    /// Jump backward by N lines from current position
    fn jump_backward(&mut self, lines: usize) -> Result<()>;

    /// Jump to absolute line number (0-indexed)
    fn jump_to_line(&mut self, line_number: usize) -> Result<()>;

    /// Search forward for a string from current position
    /// Returns the line number where found, or None
    fn search_forward(&mut self, pattern: &str) -> Result<Option<usize>>;

    /// Search backward for a string from current position
    /// Returns the line number where found, or None
    fn search_backward(&mut self, pattern: &str) -> Result<Option<usize>>;

    /// Get lines starting from the current position
    fn get_lines(&mut self, count: usize) -> Result<Vec<String>>;

    /// Get current line number (0-indexed)
    fn current_line(&self) -> usize;

    /// Get total number of lines
    fn total_lines(&self) -> usize;
}

/// A seekable buffer that maintains a line index mapping line numbers to byte positions
struct SeekableBuffer {
    file: File,
    line_offsets: Vec<u64>, // Byte offset of the start of each line
    current_line: usize,
}

impl SeekableBuffer {
    /// Create a new SeekableBuffer from a file
    fn new(mut file: File) -> Result<Self> {
        let mut line_offsets = vec![0]; // First line starts at byte 0
        let mut reader = BufReader::new(&file);
        let mut current_offset = 0u64;
        let mut buffer = String::new();

        // Build index of line start positions
        loop {
            buffer.clear();
            let bytes_read = reader.read_line(&mut buffer)?;
            if bytes_read == 0 {
                break;
            }
            current_offset += bytes_read as u64;
            line_offsets.push(current_offset);
        }

        // Remove the last offset (it's past the end of file)
        if line_offsets.len() > 1 {
            line_offsets.pop();
        }

        // Reset file position to beginning
        file.seek(SeekFrom::Start(0))?;

        Ok(Self {
            file,
            line_offsets,
            current_line: 0,
        })
    }

    /// Seek to the start of a specific line
    fn seek_to_line(&mut self, line: usize) -> Result<()> {
        let line = line.min(self.line_offsets.len().saturating_sub(1));
        let offset = self.line_offsets[line];
        self.file.seek(SeekFrom::Start(offset))?;
        self.current_line = line;
        Ok(())
    }

    /// Read lines from current position without changing current_line
    fn read_lines_from_current(&mut self, count: usize) -> Result<Vec<String>> {
        let mut reader = BufReader::new(&self.file);
        let mut lines = Vec::new();

        for _ in 0..count {
            let mut line = String::new();
            let bytes = reader.read_line(&mut line)?;
            if bytes == 0 {
                break;
            }
            // Remove trailing newline
            if line.ends_with('\n') {
                line.pop();
                if line.ends_with('\r') {
                    line.pop();
                }
            }
            lines.push(line);
        }

        Ok(lines)
    }
}

impl Seekable for SeekableBuffer {
    fn jump_forward(&mut self, lines: usize) -> Result<()> {
        let new_line = (self.current_line + lines).min(self.total_lines().saturating_sub(1));
        self.jump_to_line(new_line)
    }

    fn jump_backward(&mut self, lines: usize) -> Result<()> {
        let new_line = self.current_line.saturating_sub(lines);
        self.jump_to_line(new_line)
    }

    fn jump_to_line(&mut self, line: usize) -> Result<()> {
        self.seek_to_line(line)?;
        Ok(())
    }

    fn search_forward(&mut self, pattern: &str) -> Result<Option<usize>> {
        let start_line = self.current_line + 1;

        for line_num in start_line..self.total_lines() {
            self.seek_to_line(line_num)?;
            let lines = self.read_lines_from_current(1)?;
            if !lines.is_empty() && lines[0].contains(pattern) {
                self.current_line = line_num;
                return Ok(Some(line_num));
            }
        }

        // Restore original position if not found
        self.seek_to_line(start_line.saturating_sub(1))?;
        Ok(None)
    }

    fn search_backward(&mut self, pattern: &str) -> Result<Option<usize>> {
        let start_line = self.current_line;

        for line_num in (0..start_line).rev() {
            self.seek_to_line(line_num)?;
            let lines = self.read_lines_from_current(1)?;
            if !lines.is_empty() && lines[0].contains(pattern) {
                self.current_line = line_num;
                return Ok(Some(line_num));
            }
        }

        // Restore original position if not found
        self.seek_to_line(start_line)?;
        Ok(None)
    }

    fn get_lines(&mut self, count: usize) -> Result<Vec<String>> {
        self.seek_to_line(self.current_line)?;
        self.read_lines_from_current(count)
    }

    fn current_line(&self) -> usize {
        self.current_line
    }

    fn total_lines(&self) -> usize {
        self.line_offsets.len()
    }
}

/// Pager state and rendering
struct Pager {
    buffer: Box<dyn Seekable>,
    terminal_height: usize,
    search_pattern: String,
    status_message: String,
    display_line_numbers: bool,
    chop_long_lines: bool,
    horizontal_offset: usize,
}

impl Pager {
    fn new(
        buffer: Box<dyn Seekable>,
        display_line_numbers: bool,
        chop_long_lines: bool,
    ) -> Result<Self> {
        let (_, height) = terminal::size()?;
        Ok(Self {
            buffer,
            terminal_height: height as usize,
            search_pattern: String::new(),
            status_message: String::new(),
            display_line_numbers,
            chop_long_lines,
            horizontal_offset: 0,
        })
    }

    fn wrap_line(line: &str, width: usize) -> Vec<String> {
        if width == 0 {
            return vec![line.to_string()];
        }

        let chars: Vec<char> = line.chars().collect();
        if chars.len() <= width {
            return vec![line.to_string()];
        }

        let mut wrapped = Vec::new();
        let mut start = 0;
        while start < chars.len() {
            let end = (start + width).min(chars.len());
            wrapped.push(chars[start..end].iter().collect());
            start = end;
        }
        wrapped
    }

    fn chop_line(line: &str, width: usize, offset: usize) -> (String, bool, bool) {
        if width == 0 {
            return (String::new(), false, false);
        }

        let chars: Vec<char> = line.chars().collect();

        // Skip offset characters
        let start = offset.min(chars.len());
        let has_left = start > 0;

        // Get remaining characters after offset
        let remaining_chars = &chars[start..];

        if remaining_chars.len() <= width {
            // Everything fits
            let result: String = remaining_chars.iter().collect();
            return (result, has_left, false);
        }

        // Reserve space for the ellipsis on the right
        let chop_width = width.saturating_sub(1);
        let chopped: String = remaining_chars[..chop_width].iter().collect();
        (chopped, has_left, true)
    }

    fn render(&mut self) -> Result<()> {
        let mut stdout = io::stdout();

        // Clear screen
        queue!(
            stdout,
            terminal::Clear(ClearType::All),
            cursor::MoveTo(0, 0)
        )?;

        // Calculate how many lines we can display (reserve 1 for status bar)
        let display_lines = self.terminal_height.saturating_sub(1);
        let (term_width, _) = terminal::size()?;
        let term_width = term_width as usize;

        // Get lines to display
        let lines = if self.chop_long_lines {
            self.buffer.get_lines(display_lines)?
        } else {
            // Get more lines than display_lines to account for wrapping
            self.buffer.get_lines(display_lines * 2)?
        };

        // Display lines
        let mut screen_row = 0u16;

        if self.chop_long_lines {
            // Chop mode - truncate long lines
            if self.display_line_numbers {
                let total_lines = self.buffer.total_lines();
                let line_num_width = total_lines.to_string().len();
                let content_width = term_width.saturating_sub(line_num_width + 1);

                for (i, line) in lines.iter().enumerate() {
                    if screen_row >= display_lines as u16 {
                        break;
                    }

                    let line_num = self.buffer.current_line() + i + 1;
                    let (chopped, _has_left, has_right) =
                        Self::chop_line(line, content_width, self.horizontal_offset);

                    queue!(
                        stdout,
                        cursor::MoveTo(0, screen_row),
                        Print(format!("{:>width$} ", line_num, width = line_num_width)),
                        Print(&chopped)
                    )?;

                    if has_right {
                        queue!(
                            stdout,
                            SetBackgroundColor(Color::White),
                            SetForegroundColor(Color::Black),
                            Print("\u{ea7c}"),
                            ResetColor
                        )?;
                    }

                    screen_row += 1;
                }
            } else {
                for line in lines.iter() {
                    if screen_row >= display_lines as u16 {
                        break;
                    }

                    let (chopped, _has_left, has_right) =
                        Self::chop_line(line, term_width, self.horizontal_offset);

                    queue!(stdout, cursor::MoveTo(0, screen_row), Print(&chopped))?;

                    if has_right {
                        queue!(
                            stdout,
                            SetBackgroundColor(Color::White),
                            SetForegroundColor(Color::Black),
                            Print("\u{ea7c}"),
                            ResetColor
                        )?;
                    }

                    screen_row += 1;
                }
            }
        } else {
            // Wrap mode - wrap long lines
            if self.display_line_numbers {
                let total_lines = self.buffer.total_lines();
                let line_num_width = total_lines.to_string().len();
                let content_width = term_width.saturating_sub(line_num_width + 1);

                for (i, line) in lines.iter().enumerate() {
                    if screen_row >= display_lines as u16 {
                        break;
                    }

                    let line_num = self.buffer.current_line() + i + 1;
                    let wrapped = Self::wrap_line(line, content_width);

                    for (wrap_idx, wrapped_line) in wrapped.iter().enumerate() {
                        if screen_row >= display_lines as u16 {
                            break;
                        }

                        if wrap_idx == 0 {
                            queue!(
                                stdout,
                                cursor::MoveTo(0, screen_row),
                                Print(format!("{:>width$} ", line_num, width = line_num_width)),
                                Print(wrapped_line)
                            )?;
                        } else {
                            queue!(
                                stdout,
                                cursor::MoveTo(0, screen_row),
                                Print(format!("{:>width$} ", " ", width = line_num_width)),
                                Print(wrapped_line)
                            )?;
                        }
                        screen_row += 1;
                    }
                }
            } else {
                for line in lines.iter() {
                    if screen_row >= display_lines as u16 {
                        break;
                    }

                    let wrapped = Self::wrap_line(line, term_width);
                    for wrapped_line in wrapped {
                        if screen_row >= display_lines as u16 {
                            break;
                        }
                        queue!(stdout, cursor::MoveTo(0, screen_row), Print(wrapped_line))?;
                        screen_row += 1;
                    }
                }
            }
        }

        // Render status bar at bottom
        let current = self.buffer.current_line() + 1;
        let total = self.buffer.total_lines();
        let percentage = if total > 0 {
            (current * 100) / total
        } else {
            0
        };

        let status = if !self.status_message.is_empty() {
            self.status_message.clone()
        } else {
            format!("Line {}/{} ({}%)", current, total, percentage)
        };

        queue!(
            stdout,
            cursor::MoveTo(0, (self.terminal_height - 1) as u16),
            SetBackgroundColor(Color::White),
            SetForegroundColor(Color::Black),
            Print(format!(
                "{:width$}",
                status,
                width = terminal::size()?.0 as usize
            )),
            ResetColor
        )?;

        io::Write::flush(&mut stdout)?;
        Ok(())
    }

    fn handle_input(&mut self) -> Result<bool> {
        if let Event::Key(KeyEvent {
            code, modifiers, ..
        }) = event::read()?
        {
            self.status_message.clear();

            match code {
                KeyCode::Char('q') => return Ok(true),
                KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => return Ok(true),

                // Navigation
                KeyCode::Down | KeyCode::Char('j') => {
                    let display_lines = self.terminal_height.saturating_sub(1);
                    // When wrapping, be more conservative since lines may wrap and take more space
                    let max_line = if self.chop_long_lines {
                        self.buffer.total_lines().saturating_sub(display_lines)
                    } else {
                        // In wrap mode, allow scrolling closer to the end since we don't know
                        // how many logical lines will fit on screen until we render
                        self.buffer.total_lines().saturating_sub(1)
                    };

                    if self.buffer.current_line() >= max_line {
                        self.status_message = "Already at end".to_string();
                    } else {
                        let target = (self.buffer.current_line() + 1).min(max_line);
                        self.buffer.jump_to_line(target)?;
                    }
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    if self.buffer.current_line() == 0 {
                        self.status_message = "Already at top".to_string();
                    } else {
                        self.buffer.jump_backward(1)?;
                    }
                }
                KeyCode::PageDown | KeyCode::Char('d')
                    if code == KeyCode::PageDown || modifiers.contains(KeyModifiers::CONTROL) =>
                {
                    let display_lines = self.terminal_height.saturating_sub(1);
                    // When wrapping, be more conservative since lines may wrap and take more space
                    let max_line = if self.chop_long_lines {
                        self.buffer.total_lines().saturating_sub(display_lines)
                    } else {
                        // In wrap mode, allow scrolling closer to the end
                        self.buffer.total_lines().saturating_sub(1)
                    };

                    if self.buffer.current_line() >= max_line {
                        self.status_message = "Already at end".to_string();
                    } else {
                        let page_size = self.terminal_height.saturating_sub(1);
                        let target = (self.buffer.current_line() + page_size).min(max_line);
                        self.buffer.jump_to_line(target)?;
                    }
                }
                KeyCode::PageUp | KeyCode::Char('u')
                    if code == KeyCode::PageUp || modifiers.contains(KeyModifiers::CONTROL) =>
                {
                    if self.buffer.current_line() == 0 {
                        self.status_message = "Already at top".to_string();
                    } else {
                        let page_size = self.terminal_height.saturating_sub(1);
                        self.buffer.jump_backward(page_size)?;
                    }
                }
                KeyCode::Char('g') => {
                    self.buffer.jump_to_line(0)?;
                }
                KeyCode::Char('G') => {
                    let display_lines = self.terminal_height.saturating_sub(1);
                    let last_viewable_line = if self.chop_long_lines {
                        self.buffer.total_lines().saturating_sub(display_lines)
                    } else {
                        // In wrap mode, jump close to the end
                        self.buffer.total_lines().saturating_sub(1)
                    };
                    self.buffer.jump_to_line(last_viewable_line)?;
                }

                // Horizontal scrolling (only in chop mode)
                KeyCode::Left | KeyCode::Char('h') if self.chop_long_lines => {
                    if self.horizontal_offset > 0 {
                        self.horizontal_offset = self.horizontal_offset.saturating_sub(1);
                    } else {
                        self.status_message = "Already at left edge".to_string();
                    }
                }
                KeyCode::Right | KeyCode::Char('l') if self.chop_long_lines => {
                    self.horizontal_offset += 1;
                }
                KeyCode::Char('0') if self.chop_long_lines => {
                    self.horizontal_offset = 0;
                }

                // Search
                KeyCode::Char('/') => {
                    self.status_message = "Search: ".to_string();
                    self.render()?;

                    if let Some(pattern) = self.read_search_input()? {
                        self.search_pattern = pattern.clone();
                        if let Some(line) = self.buffer.search_forward(&pattern)? {
                            self.status_message = format!("Found at line {}", line + 1);
                        } else {
                            self.status_message = "Pattern not found".to_string();
                        }
                    }
                }
                KeyCode::Char('?') => {
                    self.status_message = "Search backward: ".to_string();
                    self.render()?;

                    if let Some(pattern) = self.read_search_input()? {
                        self.search_pattern = pattern.clone();
                        if let Some(line) = self.buffer.search_backward(&pattern)? {
                            self.status_message = format!("Found at line {}", line + 1);
                        } else {
                            self.status_message = "Pattern not found".to_string();
                        }
                    }
                }
                KeyCode::Char('n') => {
                    if !self.search_pattern.is_empty() {
                        if let Some(line) = self.buffer.search_forward(&self.search_pattern)? {
                            self.status_message = format!("Found at line {}", line + 1);
                        } else {
                            self.status_message = "Pattern not found".to_string();
                        }
                    }
                }
                KeyCode::Char('N') => {
                    if !self.search_pattern.is_empty() {
                        if let Some(line) = self.buffer.search_backward(&self.search_pattern)? {
                            self.status_message = format!("Found at line {}", line + 1);
                        } else {
                            self.status_message = "Pattern not found".to_string();
                        }
                    }
                }

                _ => {}
            }
        }

        Ok(false)
    }

    fn read_search_input(&self) -> Result<Option<String>> {
        let mut pattern = String::new();
        let status_y = (self.terminal_height - 1) as u16;

        loop {
            let mut stdout = io::stdout();
            queue!(
                stdout,
                cursor::MoveTo(0, status_y),
                terminal::Clear(ClearType::CurrentLine),
                Print(format!("Search: {}", pattern)),
                cursor::Show
            )?;
            io::Write::flush(&mut stdout)?;

            if let Event::Key(KeyEvent { code, .. }) = event::read()? {
                match code {
                    KeyCode::Enter => {
                        execute!(stdout, cursor::Hide)?;
                        return Ok(Some(pattern));
                    }
                    KeyCode::Esc => {
                        execute!(stdout, cursor::Hide)?;
                        return Ok(None);
                    }
                    KeyCode::Backspace => {
                        pattern.pop();
                    }
                    KeyCode::Char(c) => {
                        pattern.push(c);
                    }
                    _ => {}
                }
            }
        }
    }

    fn run(&mut self) -> Result<()> {
        loop {
            self.render()?;
            let should_quit = self.handle_input()?;
            if should_quit {
                break;
            }
        }
        Ok(())
    }
}

/// A simple pager implementation in Rust
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
struct Args {
    /// File to view
    file: String,

    /// Quit if the entire file fits on one screen
    #[arg(short = 'F')]
    quit_if_fits: bool,

    /// Don't clear screen on exit
    #[arg(short = 'X')]
    no_clear_on_exit: bool,

    /// Display line numbers
    #[arg(short = 'N', long = "line-numbers")]
    display_line_numbers: bool,

    /// Chop long lines instead of wrapping
    #[arg(short = 'S', long = "chop-long-lines")]
    chop_long_lines: bool,
}

fn main() -> Result<()> {
    let args = Args::parse();

    let file = File::open(&args.file).context(format!("Failed to open file: {}", args.file))?;

    let buffer = SeekableBuffer::new(file)?;

    // Check if file fits on one screen and -F flag is set
    if args.quit_if_fits {
        let (_, height) = terminal::size()?;
        let display_lines = height.saturating_sub(1) as usize;
        if buffer.total_lines() <= display_lines {
            // File fits on one screen, just print it and exit
            let mut buf = buffer;
            let total_lines = buf.total_lines();
            let lines = buf.get_lines(total_lines)?;

            if args.display_line_numbers {
                let line_num_width = total_lines.to_string().len();
                for (i, line) in lines.iter().enumerate() {
                    println!("{:>width$} {}", i + 1, line, width = line_num_width);
                }
            } else {
                for line in lines {
                    println!("{}", line);
                }
            }
            return Ok(());
        }
    }

    // Enable raw mode for terminal
    terminal::enable_raw_mode()?;
    if !args.no_clear_on_exit {
        execute!(io::stdout(), terminal::EnterAlternateScreen, cursor::Hide)?;
    } else {
        execute!(io::stdout(), cursor::Hide)?;
    }

    let result = (|| {
        let mut pager = Pager::new(
            Box::new(buffer),
            args.display_line_numbers,
            args.chop_long_lines,
        )?;
        pager.run()
    })();

    // Cleanup
    if !args.no_clear_on_exit {
        execute!(io::stdout(), cursor::Show, terminal::LeaveAlternateScreen)?;
    } else {
        execute!(io::stdout(), cursor::Show)?;
    }
    terminal::disable_raw_mode()?;

    result
}
