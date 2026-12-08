use std::{
	env, io,
	path::{Path, PathBuf},
	time::{SystemTime, UNIX_EPOCH}
};

use crossterm::{
	event::{
		self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers,
		MouseEventKind
	},
	execute,
	terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode}
};
use ratatui::{
	Frame, Terminal,
	backend::CrosstermBackend,
	layout::{Constraint, Layout},
	style::{Color, Modifier, Style},
	symbols::border,
	text::{Line, Span},
	widgets::{Block, Borders, Clear, Padding, Paragraph, Wrap}
};

use crate::{fuzzy, state::RecentEntry};

#[derive(Debug, Clone)]
struct PickerItem {
	path: PathBuf,
	file_name: String,
	display_dir: String,
	page: usize,
	last_opened_ms: u128,
	score: i32,
	name_matches: Vec<usize>,
	dir_matches: Vec<usize>
}

struct PickerState<'a> {
	entries: &'a [RecentEntry],
	home_dir: Option<PathBuf>,
	query: String,
	selected: usize,
	scroll_offset: usize,
	items: Vec<PickerItem>,
	now_ms: u128
}

impl<'a> PickerState<'a> {
	fn new(entries: &'a [RecentEntry]) -> Self {
		let home_dir = env::var_os("HOME").filter(|v| !v.is_empty()).map(PathBuf::from);
		let now_ms = SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.unwrap_or_default()
			.as_millis();
		let mut state = Self {
			entries,
			home_dir,
			query: String::new(),
			selected: 0,
			scroll_offset: 0,
			items: Vec::new(),
			now_ms
		};
		state.rebuild();
		state
	}

	fn rebuild(&mut self) {
		let query = self.query.trim();
		let mut items = Vec::new();

		for entry in self.entries {
			let file_name = entry
				.path
				.file_name()
				.map_or_else(|| entry.path.to_string_lossy().into_owned(), |n| {
					n.to_string_lossy().into_owned()
				});
			let display_dir = format_parent_dir(&entry.path, self.home_dir.as_deref());

			if query.is_empty() {
				items.push(PickerItem {
					path: entry.path.clone(),
					file_name,
					display_dir,
					page: entry.page,
					last_opened_ms: entry.last_opened_ms,
					score: 0,
					name_matches: Vec::new(),
					dir_matches: Vec::new()
				});
				continue;
			}

			// Match against "<filename> <dir>" so users can type either filename or folder tokens,
			// with a strong bonus when the filename itself matches directly.
			let combined = format!("{file_name} {display_dir}");
			let name_len = file_name.chars().count();
			let direct_name = fuzzy::fuzzy_match_title(query, &file_name);
			let combined_match = fuzzy::fuzzy_match_title(query, &combined);

			let best = match (direct_name, combined_match) {
				(Some(nm), Some(cm)) => {
					let boosted = nm.score + 50;
					if boosted >= cm.score {
						Some((boosted, nm.matched_indices, Vec::new()))
					} else {
						let (n_idx, d_idx) = split_combined_indices(&cm.matched_indices, name_len);
						Some((cm.score, n_idx, d_idx))
					}
				}
				(Some(nm), None) => Some((nm.score + 50, nm.matched_indices, Vec::new())),
				(None, Some(cm)) => {
					let (n_idx, d_idx) = split_combined_indices(&cm.matched_indices, name_len);
					Some((cm.score, n_idx, d_idx))
				}
				(None, None) => None
			};

			if let Some((score, name_matches, dir_matches)) = best {
				items.push(PickerItem {
					path: entry.path.clone(),
					file_name,
					display_dir,
					page: entry.page,
					last_opened_ms: entry.last_opened_ms,
					score,
					name_matches,
					dir_matches
				});
			}
		}

		if !query.is_empty() {
			items.sort_by(|a, b| {
				b.score
					.cmp(&a.score)
					.then_with(|| b.last_opened_ms.cmp(&a.last_opened_ms))
			});
		}

		self.items = items;
		if self.items.is_empty() {
			self.selected = 0;
			self.scroll_offset = 0;
		} else if self.selected >= self.items.len() {
			self.selected = self.items.len() - 1;
		}
	}

	fn move_selection(&mut self, delta: isize) {
		if self.items.is_empty() {
			self.selected = 0;
			self.scroll_offset = 0;
			return;
		}
		let max_idx = self.items.len() - 1;
		self.selected = if delta < 0 {
			self.selected.saturating_sub(delta.unsigned_abs())
		} else {
			self.selected.saturating_add(delta as usize).min(max_idx)
		};
	}

	fn render(&mut self, frame: &mut Frame<'_>) {
		let frame_area = frame.area();
		frame.render_widget(Clear, frame_area);

		let popup_w = ((u32::from(frame_area.width) * 4) / 5)
			.clamp(48, 120)
			.min(u32::from(frame_area.width)) as u16;
		let popup_h = ((u32::from(frame_area.height) * 4) / 5)
			.clamp(12, 36)
			.min(u32::from(frame_area.height)) as u16;

		let horiz = Layout::horizontal([
			Constraint::Fill(1),
			Constraint::Length(popup_w),
			Constraint::Fill(1)
		])
		.split(frame_area);
		let vert = Layout::vertical([
			Constraint::Fill(1),
			Constraint::Length(popup_h),
			Constraint::Fill(1)
		])
		.split(horiz[1]);
		let area = vert[1];

		let outer = Block::new()
			.title_top(Line::from(vec![
				Span::raw(" "),
				Span::styled(
					" Recent PDFs ",
					Style::new()
						.fg(Color::Black)
						.bg(Color::Cyan)
						.add_modifier(Modifier::BOLD)
				),
				Span::raw(" ")
			]))
			.title_bottom(
				Line::from(Span::styled(
					" ↑/↓: select • Enter: open • Esc: quit ",
					Style::new().fg(Color::DarkGray)
				))
				.centered()
			)
			.borders(Borders::ALL)
			.border_set(border::ROUNDED)
			.border_style(Style::new().fg(Color::Blue))
			.padding(Padding::horizontal(1));

		let inner = outer.inner(area);
		frame.render_widget(outer, area);

		let sections = Layout::vertical([
			Constraint::Length(3),
			Constraint::Fill(1),
			Constraint::Length(1)
		])
		.split(inner);

		let input_block = Block::new()
			.title_top(Span::styled(" Fuzzy Filter ", Style::new().fg(Color::Cyan)))
			.borders(Borders::ALL)
			.border_set(border::ROUNDED)
			.border_style(Style::new().fg(Color::Cyan));

		let input_line = Line::from(vec![
			Span::styled(
				" > ",
				Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
			),
			Span::raw(self.query.as_str()),
			Span::styled("█", Style::new().fg(Color::Cyan))
		]);
		frame.render_widget(Paragraph::new(input_line).block(input_block), sections[0]);

		let list_area = sections[1];
		let visible_rows = usize::from(list_area.height);
		if visible_rows > 0 {
			if self.selected < self.scroll_offset {
				self.scroll_offset = self.selected;
			} else if self.selected >= self.scroll_offset + visible_rows {
				self.scroll_offset = self.selected + 1 - visible_rows;
			}
		}

		if self.items.is_empty() {
			frame.render_widget(
				Paragraph::new(Span::styled(
					"No matching recent PDFs.",
					Style::new().fg(Color::DarkGray)
				))
				.wrap(Wrap { trim: true }),
				list_area
			);
		} else {
			let row_width = usize::from(list_area.width);
			let lines: Vec<Line<'_>> = self
				.items
				.iter()
				.enumerate()
				.skip(self.scroll_offset)
				.take(visible_rows)
				.map(|(idx, item)| {
					format_picker_row(item, idx == self.selected, row_width, self.now_ms)
				})
				.collect();
			frame.render_widget(Paragraph::new(lines), list_area);
		}

		let footer = format!("{} / {} recent PDFs", self.items.len(), self.entries.len());
		frame.render_widget(
			Paragraph::new(Span::styled(footer, Style::new().fg(Color::Blue))),
			sections[2]
		);
	}
}

/// Runs an interactive fuzzy picker over `entries` and returns the chosen PDF path, or `None` if
/// the user cancelled.
pub fn pick_recent_file(entries: &[RecentEntry]) -> io::Result<Option<PathBuf>> {
	struct Guard;
	impl Drop for Guard {
		fn drop(&mut self) {
			_ = disable_raw_mode();
			_ = execute!(
				io::stdout(),
				LeaveAlternateScreen,
				crossterm::cursor::Show,
				DisableMouseCapture
			);
		}
	}

	execute!(
		io::stdout(),
		EnterAlternateScreen,
		crossterm::cursor::Hide,
		EnableMouseCapture
	)?;
	enable_raw_mode()?;
	let _guard = Guard;

	let backend = CrosstermBackend::new(io::stdout());
	let mut terminal = Terminal::new(backend)?;
	let mut state = PickerState::new(entries);

	loop {
		terminal.draw(|frame| state.render(frame))?;

		match event::read()? {
			Event::Key(key) => {
				if key.kind == KeyEventKind::Release {
					continue;
				}
				match key.code {
					KeyCode::Esc => return Ok(None),
					KeyCode::Char('c' | 'C') if key.modifiers.contains(KeyModifiers::CONTROL) =>
						return Ok(None),
					KeyCode::Enter => {
						return Ok(state
							.items
							.get(state.selected)
							.map(|item| item.path.clone()));
					}
					KeyCode::Up => state.move_selection(-1),
					KeyCode::Down => state.move_selection(1),
					KeyCode::PageUp => state.move_selection(-10),
					KeyCode::PageDown => state.move_selection(10),
					KeyCode::Char('k' | 'p') if key.modifiers.contains(KeyModifiers::CONTROL) =>
						state.move_selection(-1),
					KeyCode::Char('j' | 'n') if key.modifiers.contains(KeyModifiers::CONTROL) =>
						state.move_selection(1),
					KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
						state.query.clear();
						state.selected = 0;
						state.scroll_offset = 0;
						state.rebuild();
					}
					KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
						let trimmed = state.query.trim_end().len();
						state.query.truncate(trimmed);
						if let Some(last_space) = state.query.rfind(char::is_whitespace) {
							state.query.truncate(last_space + 1);
						} else {
							state.query.clear();
						}
						state.selected = 0;
						state.scroll_offset = 0;
						state.rebuild();
					}
					KeyCode::Backspace => {
						if state.query.pop().is_some() {
							state.selected = 0;
							state.scroll_offset = 0;
							state.rebuild();
						}
					}
					KeyCode::Char(c)
						if !key.modifiers.intersects(
							KeyModifiers::CONTROL | KeyModifiers::SUPER | KeyModifiers::ALT
						) =>
					{
						state.query.push(c);
						state.selected = 0;
						state.scroll_offset = 0;
						state.rebuild();
					}
					_ => ()
				}
			}
			Event::Mouse(mouse) => match mouse.kind {
				MouseEventKind::ScrollUp => state.move_selection(-1),
				MouseEventKind::ScrollDown => state.move_selection(1),
				_ => ()
			},
			_ => ()
		}
	}
}

fn format_parent_dir(path: &Path, home_dir: Option<&Path>) -> String {
	let Some(parent) = path.parent() else {
		return String::new();
	};
	if let Some(home) = home_dir
		&& let Ok(stripped) = parent.strip_prefix(home)
	{
		if stripped.as_os_str().is_empty() {
			return "~".into();
		}
		return format!("~/{}", stripped.to_string_lossy());
	}
	parent.to_string_lossy().into_owned()
}

fn split_combined_indices(indices: &[usize], name_len: usize) -> (Vec<usize>, Vec<usize>) {
	let mut name_idx = Vec::new();
	let mut dir_idx = Vec::new();
	for &idx in indices {
		if idx < name_len {
			name_idx.push(idx);
		} else if idx > name_len {
			dir_idx.push(idx - name_len - 1);
		}
	}
	(name_idx, dir_idx)
}

fn format_relative_time(last_opened_ms: u128, now_ms: u128) -> String {
	let diff_secs = now_ms.saturating_sub(last_opened_ms) / 1000;
	if diff_secs < 60 {
		"just now".into()
	} else if diff_secs < 3600 {
		format!("{}m ago", diff_secs / 60)
	} else if diff_secs < 86_400 {
		format!("{}h ago", diff_secs / 3600)
	} else {
		format!("{}d ago", diff_secs / 86_400)
	}
}

fn format_picker_row(
	item: &PickerItem,
	is_selected: bool,
	row_width: usize,
	now_ms: u128
) -> Line<'_> {
	let base_style = if is_selected {
		Style::new().bg(Color::DarkGray).fg(Color::White)
	} else {
		Style::new()
	};
	let name_style = base_style.add_modifier(Modifier::BOLD);
	let dir_style = if is_selected {
		Style::new().bg(Color::DarkGray).fg(Color::Gray)
	} else {
		Style::new().fg(Color::DarkGray)
	};
	let match_style = if is_selected {
		Style::new()
			.bg(Color::DarkGray)
			.fg(Color::Yellow)
			.add_modifier(Modifier::BOLD)
	} else {
		Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD)
	};
	let meta_style = if is_selected {
		Style::new()
			.bg(Color::DarkGray)
			.fg(Color::Cyan)
			.add_modifier(Modifier::BOLD)
	} else {
		Style::new().fg(Color::Cyan)
	};

	let prefix = if is_selected { "▸ " } else { "  " };
	let right_meta = format!(
		"p. {} · {}",
		item.page + 1,
		format_relative_time(item.last_opened_ms, now_ms)
	);
	let right_len = right_meta.chars().count();

	let available_left = row_width.saturating_sub(2 + right_len + 2).max(10);
	let (name_disp, name_matches) = truncate_with_matches(&item.file_name, &item.name_matches, available_left);
	let name_disp_len = name_disp.chars().count();

	let mut spans = Vec::new();
	spans.push(Span::styled(prefix, meta_style));
	push_highlighted(&mut spans, &name_disp, &name_matches, name_style, match_style);

	let mut used = 2 + name_disp_len;
	let remaining_for_dir = available_left.saturating_sub(name_disp_len + 2);
	if !item.display_dir.is_empty() && remaining_for_dir >= 6 {
		let (dir_disp, dir_matches) =
			truncate_with_matches(&item.display_dir, &item.dir_matches, remaining_for_dir);
		let dir_len = dir_disp.chars().count();
		spans.push(Span::styled("  ", base_style));
		push_highlighted(&mut spans, &dir_disp, &dir_matches, dir_style, match_style);
		used += 2 + dir_len;
	}

	let pad = row_width.saturating_sub(used + right_len).max(1);
	spans.push(Span::styled(" ".repeat(pad), base_style));
	spans.push(Span::styled(right_meta, meta_style));

	Line::from(spans)
}

fn truncate_with_matches(text: &str, matches: &[usize], max_chars: usize) -> (String, Vec<usize>) {
	let chars: Vec<char> = text.chars().collect();
	if chars.len() <= max_chars {
		return (text.to_owned(), matches.to_vec());
	}
	let keep = max_chars.saturating_sub(1);
	let mut out: String = chars[..keep].iter().collect();
	out.push('…');
	let filtered = matches.iter().copied().filter(|&i| i < keep).collect();
	(out, filtered)
}

fn push_highlighted(
	spans: &mut Vec<Span<'_>>,
	text: &str,
	matched_indices: &[usize],
	base_style: Style,
	match_style: Style
) {
	let mut buf = String::new();
	let mut current_is_match = false;
	let mut cursor = 0usize;

	for (idx, ch) in text.chars().enumerate() {
		while cursor < matched_indices.len() && matched_indices[cursor] < idx {
			cursor += 1;
		}
		let is_match = matched_indices.get(cursor).is_some_and(|&m| m == idx);

		if idx > 0 && is_match != current_is_match {
			spans.push(Span::styled(
				std::mem::take(&mut buf),
				if current_is_match {
					match_style
				} else {
					base_style
				}
			));
		}
		current_is_match = is_match;
		buf.push(ch);
	}

	if !buf.is_empty() {
		spans.push(Span::styled(
			buf,
			if current_is_match {
				match_style
			} else {
				base_style
			}
		));
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn picker_filters_by_filename_and_path() {
		let entries = vec![
			RecentEntry {
				path: PathBuf::from("/Users/alice/papers/algebraic_topology.pdf"),
				page: 12,
				last_opened_ms: 2000
			},
			RecentEntry {
				path: PathBuf::from("/Users/alice/books/rust_programming.pdf"),
				page: 4,
				last_opened_ms: 1000
			}
		];

		let mut state = PickerState::new(&entries);
		assert_eq!(state.items.len(), 2, "empty query should list all recents");
		assert_eq!(
			state.items[0].file_name, "algebraic_topology.pdf",
			"most recent should be first"
		);

		state.query = "topolgy".into();
		state.rebuild();
		assert_eq!(state.items.len(), 1, "fuzzy typo query should match topology");
		assert_eq!(
			state.items[0].file_name, "algebraic_topology.pdf",
			"topology PDF should match"
		);

		state.query = "books rust".into();
		state.rebuild();
		assert_eq!(
			state.items.len(),
			1,
			"multi-token path+filename query should match"
		);
		assert_eq!(
			state.items[0].file_name, "rust_programming.pdf",
			"rust book should match"
		);
	}
}
