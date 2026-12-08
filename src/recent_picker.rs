use std::{
	env, io,
	path::{Path, PathBuf},
	time::{SystemTime, UNIX_EPOCH}
};

use crossterm::{
	event::{
		self, DisableMouseCapture, EnableMouseCapture, Event, EventStream, KeyCode, KeyEventKind,
		KeyModifiers, MouseEventKind
	},
	execute,
	terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode}
};
use futures_util::stream::StreamExt as _;
use ratatui::{
	Frame, Terminal,
	backend::CrosstermBackend,
	layout::{Constraint, Layout},
	style::{Color, Modifier, Style},
	symbols::border,
	text::{Line, Span},
	widgets::{Block, Borders, Clear, Padding, Paragraph, Wrap}
};

use crate::{
	fuzzy,
	reading_list::{self, ReadingItem, ResourceKind},
	state::RecentEntry
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerTab {
	Recent,
	ReadingList
}

#[derive(Debug, Clone)]
struct RecentPickerItem {
	path: PathBuf,
	file_name: String,
	display_dir: String,
	page: usize,
	last_opened_ms: u128,
	score: i32,
	name_matches: Vec<usize>,
	dir_matches: Vec<usize>
}

#[derive(Debug, Clone)]
struct ReadingPickerItem {
	source_idx: usize,
	score: i32,
	title_matches: Vec<usize>,
	section_matches: Vec<usize>
}

enum StatusKind {
	Info,
	Error
}

struct PickerState<'a> {
	tab: PickerTab,
	entries: &'a [RecentEntry],
	reading_list_path: Option<PathBuf>,
	reading_items: Vec<ReadingItem>,
	hide_completed: bool,
	home_dir: Option<PathBuf>,
	query: String,
	selected: usize,
	scroll_offset: usize,
	recent_results: Vec<RecentPickerItem>,
	reading_results: Vec<ReadingPickerItem>,
	status_msg: Option<(StatusKind, String)>,
	now_ms: u128
}

impl<'a> PickerState<'a> {
	fn new(
		entries: &'a [RecentEntry],
		reading_list_path: Option<PathBuf>,
		reading_items: Vec<ReadingItem>,
		initial_tab: PickerTab
	) -> Self {
		let home_dir = env::var_os("HOME")
			.filter(|v| !v.is_empty())
			.map(PathBuf::from);
		let now_ms = SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.unwrap_or_default()
			.as_millis();

		let tab = if !reading_items.is_empty()
			&& (initial_tab == PickerTab::ReadingList || entries.is_empty())
		{
			PickerTab::ReadingList
		} else {
			PickerTab::Recent
		};

		let mut state = Self {
			tab,
			entries,
			reading_list_path,
			reading_items,
			hide_completed: false,
			home_dir,
			query: String::new(),
			selected: 0,
			scroll_offset: 0,
			recent_results: Vec::new(),
			reading_results: Vec::new(),
			status_msg: None,
			now_ms
		};
		state.rebuild();
		state
	}

	const fn has_reading_list(&self) -> bool {
		self.reading_list_path.is_some()
	}

	fn current_len(&self) -> usize {
		match self.tab {
			PickerTab::Recent => self.recent_results.len(),
			PickerTab::ReadingList => self.reading_results.len()
		}
	}

	fn rebuild(&mut self) {
		self.rebuild_recent();
		self.rebuild_reading();

		let len = self.current_len();
		if len == 0 {
			self.selected = 0;
			self.scroll_offset = 0;
		} else if self.selected >= len {
			self.selected = len - 1;
		}
	}

	fn rebuild_recent(&mut self) {
		let query = self.query.trim();
		let mut items = Vec::new();

		for entry in self.entries {
			let file_name = entry.path.file_name().map_or_else(
				|| entry.path.to_string_lossy().into_owned(),
				|n| n.to_string_lossy().into_owned()
			);
			let display_dir = format_parent_dir(&entry.path, self.home_dir.as_deref());

			if query.is_empty() {
				items.push(RecentPickerItem {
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
				items.push(RecentPickerItem {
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

		self.recent_results = items;
	}

	fn rebuild_reading(&mut self) {
		let query = self.query.trim();
		let mut items = Vec::new();

		for (source_idx, item) in self.reading_items.iter().enumerate() {
			if self.hide_completed && item.checked {
				continue;
			}

			if query.is_empty() {
				items.push(ReadingPickerItem {
					source_idx,
					score: 0,
					title_matches: Vec::new(),
					section_matches: Vec::new()
				});
				continue;
			}

			let title_len = item.title.chars().count();
			let section_len = item.section.chars().count();
			let direct_title = fuzzy::fuzzy_match_title(query, &item.title);
			let combined = format!("{} {} {}", item.title, item.section, item.url);
			let combined_match = fuzzy::fuzzy_match_title(query, &combined);

			let best = match (direct_title, combined_match) {
				(Some(tm), Some(cm)) => {
					let boosted = tm.score + 50;
					if boosted >= cm.score {
						Some((boosted, tm.matched_indices, Vec::new()))
					} else {
						let (t_idx, s_idx) =
							split_reading_indices(&cm.matched_indices, title_len, section_len);
						Some((cm.score, t_idx, s_idx))
					}
				}
				(Some(tm), None) => Some((tm.score + 50, tm.matched_indices, Vec::new())),
				(None, Some(cm)) => {
					let (t_idx, s_idx) =
						split_reading_indices(&cm.matched_indices, title_len, section_len);
					Some((cm.score, t_idx, s_idx))
				}
				(None, None) => None
			};

			if let Some((score, title_matches, section_matches)) = best {
				items.push(ReadingPickerItem {
					source_idx,
					score,
					title_matches,
					section_matches
				});
			}
		}

		if !query.is_empty() {
			items.sort_by(|a, b| {
				b.score
					.cmp(&a.score)
					.then_with(|| a.source_idx.cmp(&b.source_idx))
			});
		}

		self.reading_results = items;
	}

	fn move_selection(&mut self, delta: isize) {
		let len = self.current_len();
		if len == 0 {
			self.selected = 0;
			self.scroll_offset = 0;
			return;
		}
		let max_idx = len - 1;
		self.selected = if delta < 0 {
			self.selected.saturating_sub(delta.unsigned_abs())
		} else {
			self.selected.saturating_add(delta as usize).min(max_idx)
		};
	}

	fn switch_tab(&mut self) {
		if !self.has_reading_list() {
			return;
		}
		self.tab = match self.tab {
			PickerTab::Recent => PickerTab::ReadingList,
			PickerTab::ReadingList => PickerTab::Recent
		};
		self.selected = 0;
		self.scroll_offset = 0;
		self.status_msg = None;
		self.rebuild();
	}

	fn selected_reading_source_idx(&self) -> Option<usize> {
		if self.tab != PickerTab::ReadingList {
			return None;
		}
		self.reading_results
			.get(self.selected)
			.map(|item| item.source_idx)
	}

	fn toggle_selected_reading_checked(&mut self) {
		let Some(source_idx) = self.selected_reading_source_idx() else {
			return;
		};
		let Some(path) = self.reading_list_path.as_deref() else {
			return;
		};
		let line_index = self.reading_items[source_idx].line_index;
		match reading_list::toggle_checked(path, line_index) {
			Ok(new_checked) => {
				self.reading_items[source_idx].checked = new_checked;
				let label = if new_checked {
					"Marked done [x]"
				} else {
					"Marked unread [ ]"
				};
				let title = self.reading_items[source_idx].title.clone();
				self.status_msg = Some((StatusKind::Info, format!("{label}: {title}")));
				self.rebuild_reading();
				let len = self.current_len();
				if len == 0 {
					self.selected = 0;
				} else if self.selected >= len {
					self.selected = len - 1;
				}
			}
			Err(e) => {
				self.status_msg = Some((StatusKind::Error, format!("Couldn't update markdown: {e}")));
			}
		}
	}

	fn reload_reading_list(&mut self) {
		let Some(path) = self.reading_list_path.as_deref() else {
			return;
		};
		if let Ok(items) = reading_list::load_reading_list(path) {
			self.reading_items = items;
			self.rebuild_reading();
			let len = self.current_len();
			if len == 0 {
				self.selected = 0;
			} else if self.selected >= len {
				self.selected = len - 1;
			}
		}
	}

	fn archive_selected_reading(&mut self) {
		let Some(source_idx) = self.selected_reading_source_idx() else {
			return;
		};
		let Some(path) = self.reading_list_path.clone() else {
			return;
		};
		let line_index = self.reading_items[source_idx].line_index;
		match reading_list::archive_item(&path, line_index) {
			Ok((item, archive_path)) => {
				self.reload_reading_list();
				let archive_name = archive_path
					.file_name()
					.map_or_else(|| "archive".into(), |n| n.to_string_lossy());
				self.status_msg = Some((
					StatusKind::Info,
					format!("Archived '{}' -> {archive_name}", item.title)
				));
			}
			Err(e) => {
				self.status_msg = Some((StatusKind::Error, e));
			}
		}
	}

	fn archive_all_read_items(&mut self) {
		if self.tab != PickerTab::ReadingList {
			return;
		}
		let Some(path) = self.reading_list_path.clone() else {
			return;
		};
		match reading_list::archive_all_read(&path) {
			Ok((archived, archive_path)) => {
				if archived.is_empty() {
					self.status_msg = Some((
						StatusKind::Info,
						"No checked [x] items to archive (press Ctrl+X to mark done)".into()
					));
				} else {
					self.reload_reading_list();
					let archive_name = archive_path
						.file_name()
						.map_or_else(|| "archive".into(), |n| n.to_string_lossy());
					self.status_msg = Some((
						StatusKind::Info,
						format!("Archived {} read item(s) -> {archive_name}", archived.len())
					));
				}
			}
			Err(e) => {
				self.status_msg = Some((StatusKind::Error, e));
			}
		}
	}

	fn render(&mut self, frame: &mut Frame<'_>) {
		let frame_area = frame.area();
		frame.render_widget(Clear, frame_area);

		let popup_w = ((u32::from(frame_area.width) * 9) / 10)
			.clamp(56, 140)
			.min(u32::from(frame_area.width)) as u16;
		let popup_h = ((u32::from(frame_area.height) * 4) / 5)
			.clamp(14, 42)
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

		let active_tab_style = Style::new()
			.fg(Color::Black)
			.bg(Color::Cyan)
			.add_modifier(Modifier::BOLD);
		let inactive_tab_style = Style::new().fg(Color::DarkGray);

		let mut title_spans = vec![Span::raw(" ")];
		let recent_label = format!(" Recent PDFs ({}) ", self.entries.len());
		title_spans.push(Span::styled(
			recent_label,
			if self.tab == PickerTab::Recent {
				active_tab_style
			} else {
				inactive_tab_style
			}
		));

		if self.has_reading_list() {
			let unread = self.reading_items.iter().filter(|i| !i.checked).count();
			let rl_label = format!(" Reading List ({unread} unread) ");
			title_spans.push(Span::raw(" "));
			title_spans.push(Span::styled(
				rl_label,
				if self.tab == PickerTab::ReadingList {
					active_tab_style
				} else {
					inactive_tab_style
				}
			));
		}
		title_spans.push(Span::raw(" "));

		let bottom_hint = match self.tab {
			PickerTab::Recent if self.has_reading_list() =>
				" Tab: Reading List • ↑/↓: select • Enter: open • Esc: quit ",
			PickerTab::Recent => " ↑/↓: select • Enter: open • Esc: quit ",
			PickerTab::ReadingList =>
				" Tab: Recent • Enter: read • Ctrl+O: browser • Ctrl+X: [x] • Ctrl+A: archive • Ctrl+D: archive all [x] • Ctrl+H: unread "
		};

		let outer = Block::new()
			.title_top(Line::from(title_spans))
			.title_bottom(
				Line::from(Span::styled(bottom_hint, Style::new().fg(Color::DarkGray))).centered()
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

		let filter_title = match self.tab {
			PickerTab::Recent => " Fuzzy Filter Recent PDFs ",
			PickerTab::ReadingList if self.hide_completed =>
				" Fuzzy Filter Reading List (unread only) ",
			PickerTab::ReadingList => " Fuzzy Filter Reading List "
		};
		let input_block = Block::new()
			.title_top(Span::styled(filter_title, Style::new().fg(Color::Cyan)))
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

		let row_width = usize::from(list_area.width);
		match self.tab {
			PickerTab::Recent => {
				if self.recent_results.is_empty() {
					let msg = if self.entries.is_empty() {
						"No recent PDFs yet. Press Tab to browse your Reading List."
					} else {
						"No matching recent PDFs."
					};
					frame.render_widget(
						Paragraph::new(Span::styled(msg, Style::new().fg(Color::DarkGray)))
							.wrap(Wrap { trim: true }),
						list_area
					);
				} else {
					let lines: Vec<Line<'_>> = self
						.recent_results
						.iter()
						.enumerate()
						.skip(self.scroll_offset)
						.take(visible_rows)
						.map(|(idx, item)| {
							format_recent_row(item, idx == self.selected, row_width, self.now_ms)
						})
						.collect();
					frame.render_widget(Paragraph::new(lines), list_area);
				}
			}
			PickerTab::ReadingList => {
				if self.reading_results.is_empty() {
					frame.render_widget(
						Paragraph::new(Span::styled(
							"No matching reading list items.",
							Style::new().fg(Color::DarkGray)
						))
						.wrap(Wrap { trim: true }),
						list_area
					);
				} else {
					let lines: Vec<Line<'_>> = self
						.reading_results
						.iter()
						.enumerate()
						.skip(self.scroll_offset)
						.take(visible_rows)
						.map(|(idx, item)| {
							format_reading_row(
								&self.reading_items[item.source_idx],
								item,
								idx == self.selected,
								row_width
							)
						})
						.collect();
					frame.render_widget(Paragraph::new(lines), list_area);
				}
			}
		}

		let footer_span = if let Some((kind, msg)) = &self.status_msg {
			let color = match kind {
				StatusKind::Info => Color::Green,
				StatusKind::Error => Color::Red
			};
			Span::styled(msg.as_str(), Style::new().fg(color))
		} else {
			let summary = match self.tab {
				PickerTab::Recent => format!(
					"{} / {} recent PDFs",
					self.recent_results.len(),
					self.entries.len()
				),
				PickerTab::ReadingList => {
					let done = self.reading_items.iter().filter(|i| i.checked).count();
					let cached = self
						.reading_items
						.iter()
						.filter(|i| i.cached_pdf.is_some())
						.count();
					format!(
						"{} / {} items • {done} done • {cached} cached",
						self.reading_results.len(),
						self.reading_items.len()
					)
				}
			};
			Span::styled(summary, Style::new().fg(Color::Blue))
		};

		frame.render_widget(Paragraph::new(footer_span), sections[2]);
	}
}

enum PickerStep {
	Continue,
	Cancel,
	Selected(PathBuf)
}

fn process_picker_event(
	terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
	state: &mut PickerState<'_>,
	ev: &Event
) -> io::Result<PickerStep> {
	match ev {
		Event::Key(key) => {
			if key.kind == KeyEventKind::Release {
				return Ok(PickerStep::Continue);
			}
			match key.code {
				KeyCode::Esc => return Ok(PickerStep::Cancel),
				KeyCode::Char('c' | 'C') if key.modifiers.contains(KeyModifiers::CONTROL) =>
					return Ok(PickerStep::Cancel),
				KeyCode::Tab | KeyCode::BackTab => state.switch_tab(),
				KeyCode::Enter if key.modifiers.contains(KeyModifiers::ALT) => {
					if let Some(idx) = state.selected_reading_source_idx() {
						open_reading_in_browser(state, idx);
					}
				}
				KeyCode::Enter => match state.tab {
					PickerTab::Recent => {
						if let Some(item) = state.recent_results.get(state.selected) {
							return Ok(PickerStep::Selected(item.path.clone()));
						}
					}
					PickerTab::ReadingList => {
						if let Some(idx) = state.selected_reading_source_idx() {
							if state.reading_items[idx].kind == ResourceKind::BrowserPreferred {
								open_reading_in_browser(state, idx);
							} else if let Some(pdf_path) =
								fetch_reading_for_tdf(terminal, state, idx, false)?
							{
								return Ok(PickerStep::Selected(pdf_path));
							}
						}
					}
				},
				KeyCode::Char('o' | 'O') if key.modifiers.contains(KeyModifiers::CONTROL) => {
					if let Some(idx) = state.selected_reading_source_idx() {
						open_reading_in_browser(state, idx);
					}
				}
				KeyCode::Char('r' | 'R') if key.modifiers.contains(KeyModifiers::CONTROL) => {
					if let Some(idx) = state.selected_reading_source_idx()
						&& let Some(pdf_path) = fetch_reading_for_tdf(terminal, state, idx, true)?
					{
						return Ok(PickerStep::Selected(pdf_path));
					}
				}
				KeyCode::Char('x' | 'X') if key.modifiers.contains(KeyModifiers::CONTROL) => {
					state.toggle_selected_reading_checked();
				}
				KeyCode::Char('a' | 'A') if key.modifiers.contains(KeyModifiers::CONTROL) => {
					state.archive_selected_reading();
				}
				KeyCode::Char('d' | 'D') if key.modifiers.contains(KeyModifiers::CONTROL) => {
					state.archive_all_read_items();
				}
				KeyCode::Char(' ')
					if state.tab == PickerTab::ReadingList && state.query.is_empty() =>
				{
					state.toggle_selected_reading_checked();
				}
				KeyCode::Char('h' | 'H') if key.modifiers.contains(KeyModifiers::CONTROL) => {
					if state.tab == PickerTab::ReadingList {
						state.hide_completed = !state.hide_completed;
						state.selected = 0;
						state.scroll_offset = 0;
						state.status_msg = Some((
							StatusKind::Info,
							if state.hide_completed {
								"Hiding completed [x] items".into()
							} else {
								"Showing all items".into()
							}
						));
						state.rebuild();
					}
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
					state.status_msg = None;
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
					state.status_msg = None;
					state.rebuild();
				}
				KeyCode::Backspace => {
					if state.query.pop().is_some() {
						state.selected = 0;
						state.scroll_offset = 0;
						state.status_msg = None;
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
					state.status_msg = None;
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

	Ok(PickerStep::Continue)
}

/// Runs the interactive startup fuzzy picker (Recent PDFs + Reading List) and returns the local
/// PDF path to open in `tdf`, or `None` if the user exited.
pub fn pick_recent_file(
	entries: &[RecentEntry],
	reading_list_path: Option<&Path>,
	initial_tab: PickerTab
) -> io::Result<Option<PathBuf>> {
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

	let reading_items = reading_list_path
		.and_then(|p| reading_list::load_reading_list(p).ok())
		.unwrap_or_default();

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
	let mut state = PickerState::new(
		entries,
		reading_list_path.map(Path::to_path_buf),
		reading_items,
		initial_tab
	);

	loop {
		terminal.draw(|frame| state.render(frame))?;
		let ev = event::read()?;
		match process_picker_event(&mut terminal, &mut state, &ev)? {
			PickerStep::Continue => (),
			PickerStep::Cancel => return Ok(None),
			PickerStep::Selected(path) => return Ok(Some(path))
		}
	}
}

/// Runs the fuzzy picker inside an already-running `tdf` session, reusing its `Terminal` and
/// `EventStream` with zero terminal flicker.
pub async fn pick_recent_file_in_viewer(
	terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
	ev_stream: &mut EventStream,
	entries: &[RecentEntry],
	reading_list_path: Option<&Path>,
	initial_tab: PickerTab
) -> io::Result<Option<PathBuf>> {
	let reading_items = reading_list_path
		.and_then(|p| reading_list::load_reading_list(p).ok())
		.unwrap_or_default();

	let mut state = PickerState::new(
		entries,
		reading_list_path.map(Path::to_path_buf),
		reading_items,
		initial_tab
	);

	loop {
		terminal.draw(|frame| state.render(frame))?;
		let Some(ev) = ev_stream.next().await else {
			return Ok(None);
		};
		let ev = ev?;
		match process_picker_event(terminal, &mut state, &ev)? {
			PickerStep::Continue => (),
			PickerStep::Cancel => return Ok(None),
			PickerStep::Selected(path) => return Ok(Some(path))
		}
	}
}

fn open_reading_in_browser(state: &mut PickerState<'_>, idx: usize) {
	let url = state.reading_items[idx].url.clone();
	let title = state.reading_items[idx].title.clone();
	match reading_list::open_in_browser(&url) {
		Ok(()) => {
			state.status_msg = Some((StatusKind::Info, format!("Opened in browser: {title}")));
		}
		Err(e) => {
			state.status_msg = Some((StatusKind::Error, e));
		}
	}
}

fn fetch_reading_for_tdf(
	terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
	state: &mut PickerState<'_>,
	idx: usize,
	force_refresh: bool
) -> io::Result<Option<PathBuf>> {
	let title = state.reading_items[idx].title.clone();
	let url = state.reading_items[idx].url.clone();
	let already_cached = !force_refresh && state.reading_items[idx].cached_pdf.is_some();

	if !already_cached {
		let action = if state.reading_items[idx].kind == ResourceKind::Pdf {
			"Downloading PDF"
		} else {
			"Rendering article to PDF"
		};
		state.status_msg = Some((StatusKind::Info, format!("{action}: {title}...")));
		terminal.draw(|frame| state.render(frame))?;
	}

	match reading_list::fetch_or_render_pdf(&title, &url, force_refresh) {
		Ok(pdf_path) => {
			state.reading_items[idx].cached_pdf = Some(pdf_path.clone());
			Ok(Some(pdf_path))
		}
		Err(e) => {
			state.status_msg = Some((
				StatusKind::Error,
				format!("{e} (press Ctrl+O to open in browser)")
			));
			Ok(None)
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

fn split_reading_indices(
	indices: &[usize],
	title_len: usize,
	section_len: usize
) -> (Vec<usize>, Vec<usize>) {
	let mut title_idx = Vec::new();
	let mut section_idx = Vec::new();
	let sec_start = title_len + 1;
	let sec_end = sec_start + section_len;
	for &idx in indices {
		if idx < title_len {
			title_idx.push(idx);
		} else if idx >= sec_start && idx < sec_end {
			section_idx.push(idx - sec_start);
		}
	}
	(title_idx, section_idx)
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

fn format_recent_row(
	item: &RecentPickerItem,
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
	let (name_disp, name_matches) =
		truncate_with_matches(&item.file_name, &item.name_matches, available_left);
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

fn format_reading_row<'a>(
	source: &'a ReadingItem,
	matched: &ReadingPickerItem,
	is_selected: bool,
	row_width: usize
) -> Line<'a> {
	let bg = is_selected.then_some(Color::DarkGray);
	let with_bg = |mut s: Style| {
		if let Some(c) = bg {
			s = s.bg(c);
		}
		s
	};

	let base_style = with_bg(if is_selected {
		Style::new().fg(Color::White)
	} else {
		Style::new()
	});
	let title_style = with_bg(if source.checked {
		Style::new().fg(Color::DarkGray)
	} else if is_selected {
		Style::new().fg(Color::White).add_modifier(Modifier::BOLD)
	} else {
		Style::new().add_modifier(Modifier::BOLD)
	});
	let match_style = with_bg(Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD));
	let check_style = with_bg(Style::new().fg(if source.checked {
		Color::Green
	} else {
		Color::DarkGray
	}));
	let badge_color = match source.kind {
		ResourceKind::Pdf => Color::Cyan,
		ResourceKind::Article => Color::Magenta,
		ResourceKind::BrowserPreferred => Color::Yellow
	};
	let badge_style = with_bg(Style::new().fg(badge_color));
	let section_style = with_bg(Style::new().fg(if is_selected {
		Color::Gray
	} else {
		Color::DarkGray
	}));
	let cached_style = with_bg(Style::new().fg(Color::Green));

	let prefix = if is_selected { "▸ " } else { "  " };
	let checkbox = if source.checked { "[x] " } else { "[ ] " };
	let badge = format!("[{:^4}] ", source.kind.badge());
	let cached_badge = if source.cached_pdf.is_some() {
		" ●"
	} else {
		""
	};

	let fixed_left = 2 + 4 + badge.chars().count();
	let cached_len = cached_badge.chars().count();
	let max_section = (row_width / 4).clamp(10, 30);
	let show_section = !source.section.is_empty() && row_width > fixed_left + max_section + 20;
	let (sec_disp, sec_matches) = if show_section {
		truncate_with_matches(&source.section, &matched.section_matches, max_section)
	} else {
		(String::new(), Vec::new())
	};
	let sec_len = sec_disp.chars().count();
	let right_len = if show_section {
		2 + sec_len + cached_len
	} else {
		cached_len
	};

	let title_budget = row_width.saturating_sub(fixed_left + right_len + 1).max(10);
	let (title_disp, title_matches) =
		truncate_with_matches(&source.title, &matched.title_matches, title_budget);
	let title_len = title_disp.chars().count();

	let mut spans = Vec::new();
	spans.push(Span::styled(prefix, with_bg(Style::new().fg(Color::Cyan))));
	spans.push(Span::styled(checkbox, check_style));
	spans.push(Span::styled(badge, badge_style));
	push_highlighted(&mut spans, &title_disp, &title_matches, title_style, match_style);

	let used = fixed_left + title_len + right_len;
	let pad = row_width.saturating_sub(used).max(1);
	spans.push(Span::styled(" ".repeat(pad), base_style));

	if show_section {
		spans.push(Span::styled("  ", base_style));
		push_highlighted(&mut spans, &sec_disp, &sec_matches, section_style, match_style);
	}
	if !cached_badge.is_empty() {
		spans.push(Span::styled(cached_badge, cached_style));
	}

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

		let mut state = PickerState::new(&entries, None, Vec::new(), PickerTab::Recent);
		assert_eq!(
			state.recent_results.len(),
			2,
			"empty query should list all recents"
		);
		assert_eq!(
			state.recent_results[0].file_name, "algebraic_topology.pdf",
			"most recent should be first"
		);

		state.query = "topolgy".into();
		state.rebuild();
		assert_eq!(
			state.recent_results.len(),
			1,
			"fuzzy typo query should match topology"
		);
		assert_eq!(
			state.recent_results[0].file_name, "algebraic_topology.pdf",
			"topology PDF should match"
		);

		state.query = "books rust".into();
		state.rebuild();
		assert_eq!(
			state.recent_results.len(),
			1,
			"multi-token path+filename query should match"
		);
		assert_eq!(
			state.recent_results[0].file_name, "rust_programming.pdf",
			"rust book should match"
		);
	}

	#[test]
	fn picker_filters_reading_list_and_hides_completed() {
		let items = vec![
			ReadingItem {
				line_index: 1,
				checked: false,
				section: "1. CPU Microarchitecture".into(),
				title: "Chips and Cheese".into(),
				url: "https://chipsandcheese.com/archive".into(),
				kind: ResourceKind::Article,
				cached_pdf: None
			},
			ReadingItem {
				line_index: 2,
				checked: true,
				section: "4. Concurrency".into(),
				title: "Mara Bos - Rust Atomics and Locks".into(),
				url: "https://mara.nl/atomics/".into(),
				kind: ResourceKind::Article,
				cached_pdf: None
			}
		];

		let mut state = PickerState::new(
			&[],
			Some(PathBuf::from("/tmp/list.md")),
			items,
			PickerTab::ReadingList
		);
		assert_eq!(state.tab, PickerTab::ReadingList, "should open on ReadingList");
		assert_eq!(state.reading_results.len(), 2, "should show both items");

		state.hide_completed = true;
		state.rebuild();
		assert_eq!(
			state.reading_results.len(),
			1,
			"hide_completed should filter out checked items"
		);

		state.hide_completed = false;
		state.query = "atomcs".into();
		state.rebuild();
		assert_eq!(
			state.reading_results.len(),
			1,
			"typo fuzzy query should match Atomics"
		);
		assert_eq!(
			state.reading_results[0].source_idx, 1,
			"should match Mara Bos item"
		);
	}
}
