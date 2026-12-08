use std::{borrow::Cow, io::stdout, num::NonZeroUsize};

use crossterm::{
	event::{
		Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags,
		MouseEventKind, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags
	},
	execute,
	terminal::{
		BeginSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode,
		enable_raw_mode
	}
};
use kittage::display::DisplayLocation;
use ratatui::{
	Frame,
	layout::{Constraint, Flex, Layout, Position, Rect},
	prelude::{Line, Text},
	style::{Color, Modifier, Style},
	symbols::border,
	text::Span,
	widgets::{Block, Borders, Clear, Padding, Paragraph, Wrap}
};
use ratatui_image::{FontSize, Image};

use crate::{
	FitOrFill,
	converter::{ConvertedImage, MaybeTransferred},
	fuzzy, keyboard_enhancement_enabled,
	kitty::{KittyDisplay, KittyReadyToDisplay},
	renderer::{PageText, RenderError, TocEntry, fill_default},
	skip::Skip
};

const MAX_FULLTEXT_RESULTS: usize = 200;
const MAX_JUMP_HISTORY: usize = 200;

#[derive(Default)]
struct JumpHistory {
	back: Vec<usize>,
	forward: Vec<usize>
}

impl JumpHistory {
	fn record(&mut self, from_page: usize) {
		if self.back.last().copied() != Some(from_page) {
			self.back.push(from_page);
			if self.back.len() > MAX_JUMP_HISTORY {
				self.back.remove(0);
			}
		}
		self.forward.clear();
	}

	fn back(&mut self, current_page: usize) -> Option<usize> {
		while let Some(prev) = self.back.pop() {
			if prev != current_page {
				self.forward.push(current_page);
				return Some(prev);
			}
		}
		None
	}

	fn forward(&mut self, current_page: usize) -> Option<usize> {
		while let Some(next) = self.forward.pop() {
			if next != current_page {
				self.back.push(current_page);
				return Some(next);
			}
		}
		None
	}

	fn clamp(&mut self, n_pages: usize) {
		let max_page = n_pages.saturating_sub(1);
		for p in &mut self.back {
			*p = (*p).min(max_page);
		}
		for p in &mut self.forward {
			*p = (*p).min(max_page);
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PopupMode {
	Contents,
	FullText
}

#[derive(Debug, Clone)]
struct PopupItem {
	page: usize,
	depth: usize,
	text: String,
	score: i32,
	matched_indices: Vec<usize>
}

struct FuzzyPopup {
	mode: PopupMode,
	query: String,
	selected: usize,
	scroll_offset: usize,
	results: Vec<PopupItem>
}

#[derive(Default)]
struct PageTextIndex {
	pages: Vec<Option<Vec<String>>>,
	indexed_count: usize,
	requested: bool
}

impl PageTextIndex {
	fn reset(&mut self, n_pages: usize) {
		self.pages = vec![None; n_pages];
		self.indexed_count = 0;
		self.requested = false;
	}

	fn is_complete(&self) -> bool {
		self.indexed_count >= self.pages.len()
	}
}

pub struct Tui {
	name: String,
	pub page: usize,
	last_render: LastRender,
	bottom_msg: BottomMessage,
	// we use `prev_msg` to, for example, restore the 'search results' message on the bottom after
	// jumping to a specific page
	prev_msg: Option<BottomMessage>,
	rendered: Vec<RenderedInfo>,
	toc: Vec<TocEntry>,
	text_index: PageTextIndex,
	popup: Option<FuzzyPopup>,
	history: JumpHistory,
	page_constraints: PageConstraints,
	showing_help_msg: bool,
	is_kitty: bool,
	resumed_from_saved: bool,
	zoom: Option<Zoom>
}

#[derive(Default)]
struct LastRender {
	// Used as a way to track if we need to draw the images, to save ratatui from doing a lot of
	// diffing work
	rect: Rect,
	pages_shown: usize,
	unused_width: u16
}

#[derive(Default)]
pub enum BottomMessage {
	#[default]
	Help,
	SearchResults(String),
	Error(String),
	Input(InputCommand),
	Reloaded,
	Resumed(usize),
	Status(String)
}

pub enum InputCommand {
	GoToPage(usize),
	Search(String)
}

struct PageConstraints {
	max_wide: Option<NonZeroUsize>,
	r_to_l: bool
}

#[derive(Default, Debug, Clone, Copy)]
struct Zoom {
	// just how much 'zoom' you have. 0 means it fills the screen (instead of fits), such
	// that one axis is fully on-screen
	level: i16,
	// how many terminal-cells worth of content overflow the left side of the screen (and are thus
	// not displayed)
	cell_pan_from_left: u16,
	// how many terminal-cells worth of content overflow the top side of the screen (and are thus
	// not displayed)
	cell_pan_from_top: u16
}
impl Zoom {
	/// Returns the zoom factor, where 1 is the default and means fill-screen
	fn factor(self) -> f32 {
		// TODO: Make these configurable once we have a good way to set options after startup
		const ZOOM_RATE: f32 = 1.1;
		const ZOOM_RATE_GRANULAR: f32 = 1.05;

		if self.level > 0 {
			ZOOM_RATE.powi(self.level.into())
		} else {
			// use a more granular zoom rate for the steps between fit-screen and fill-screen
			ZOOM_RATE_GRANULAR.powi(self.level.into())
		}
	}

	fn step_in(&mut self) {
		self.level = self.level.saturating_add(1);
	}
	fn step_out(&mut self) {
		self.level = self.level.saturating_sub(1);
	}

	// TODO: Make this configurable, maybe allow fractional steps?
	// With fractional steps, it might also be a good idea to have these
	// have the same ratio as the font aspect ratio.
	const PAN_STEP_X: i16 = 2;
	const PAN_STEP_Y: i16 = 1;

	fn pan(&mut self, direction: Direction) {
		let (target, sign) = match direction {
			Direction::Up => (&mut self.cell_pan_from_top, -1),
			Direction::Down => (&mut self.cell_pan_from_top, 1),
			Direction::Left => (&mut self.cell_pan_from_left, -1),
			Direction::Right => (&mut self.cell_pan_from_left, 1)
		};
		let step = if direction.is_vertical() {
			Self::PAN_STEP_Y
		} else {
			Self::PAN_STEP_X
		};
		*target = target.saturating_add_signed(sign * step);
	}
	fn pan_bottom(&mut self) {
		self.cell_pan_from_top = 0;
	}
	fn pan_top(&mut self) {
		self.cell_pan_from_top = u16::MAX;
	}
	fn pan_left(&mut self) {
		self.cell_pan_from_left = 0;
	}
	fn pan_right(&mut self) {
		self.cell_pan_from_left = u16::MAX;
	}
}
#[derive(Clone, Copy, Debug)]
enum Direction {
	Up,
	Down,
	Left,
	Right
}
impl Direction {
	/// Flips the directions for vertical and horizonal panning.
	fn flip_mouse_xy(self) -> Self {
		match self {
			Self::Up => Self::Left,
			Self::Left => Self::Up,
			Self::Down => Self::Right,
			Self::Right => Self::Down
		}
	}
	fn is_vertical(self) -> bool {
		match self {
			Self::Up | Self::Down => true,
			Self::Left | Self::Right => false
		}
	}
}

// This seems like a kinda weird struct because it holds two optionals but any representation
// within it is valid; I think it's the best way to represent it
#[derive(Default)]
pub struct RenderedInfo {
	// The image, if it has been rendered by `Converter` to that struct
	img: Option<ConvertedImage>,
	// The number of results for the current search term that have been found on this page. None if
	// we haven't checked this page yet
	// Also this isn't the most efficient representation of this value, but it's accurate, so like
	// whatever I guess
	num_results: Option<usize>
}

#[derive(PartialEq)]
pub struct RenderLayout {
	pub page_area: Rect,
	pub top_and_bottom: Option<(Rect, Rect)>
}

impl Tui {
	#[must_use]
	pub fn new(
		name: String,
		max_wide: Option<NonZeroUsize>,
		r_to_l: bool,
		is_kitty: bool,
		initial_page: usize
	) -> Self {
		Self {
			name,
			page: initial_page,
			prev_msg: None,
			bottom_msg: BottomMessage::Help,
			last_render: LastRender::default(),
			rendered: vec![],
			toc: vec![],
			text_index: PageTextIndex::default(),
			popup: None,
			history: JumpHistory::default(),
			page_constraints: PageConstraints { max_wide, r_to_l },
			showing_help_msg: false,
			is_kitty,
			resumed_from_saved: initial_page > 0,
			zoom: None
		}
	}

	#[must_use]
	pub fn main_layout(frame: &Frame<'_>, fullscreened: bool) -> RenderLayout {
		if fullscreened {
			RenderLayout {
				page_area: frame.area(),
				top_and_bottom: None
			}
		} else {
			let layout = Layout::default()
				.constraints([
					Constraint::Length(3),
					Constraint::Fill(1),
					Constraint::Length(3)
				])
				.horizontal_margin(2)
				.vertical_margin(1)
				.split(frame.area());

			RenderLayout {
				page_area: layout[1],
				top_and_bottom: Some((layout[0], layout[2]))
			}
		}
	}

	fn render_zoomed<'s>(
		// area of the 'fit-screen' page
		mut img_area: Rect,
		font_size: FontSize,
		zoom: &mut Zoom,
		img: &'s mut MaybeTransferred,
		page_num: usize,
		img_cell_w: u16,
		img_cell_h: u16
	) -> KittyDisplay<'s> {
		log::debug!("zoom is {zoom:#?}");
		log::debug!("page area is {img_area:#?}");
		log::debug!("img dimensions are {img_cell_w}x{img_cell_h}");

		// Dimensions of the section of the image to be displayed.
		// Kittage calls this the "image area to display".
		// We need to shrink this or the page area in order to zoom in or out,
		// respectively.
		let mut img_section_w = f32::from(img_cell_w);
		let mut img_section_h = f32::from(img_cell_h);

		let zoom_factor = zoom.factor();

		if zoom_factor >= 1.0 {
			// Use a smaller section of the image. This efficively zooms into that section.
			img_section_w /= zoom_factor;
			img_section_h /= zoom_factor;
		} else {
			// Shrink the page area, such that the fill-screen conversion
			// will zoom out of the image.
			let initial_page_w = f32::from(img_area.width);
			let initial_page_h = f32::from(img_area.height);

			// how many pages the image is wide/high
			let img_page_w_ratio = img_section_w / initial_page_w;
			let img_page_h_ratio = img_section_h / initial_page_h;

			fn shrink_move_page(dim: &mut u16, pos: &mut u16, axis_zoom_factor: f32) {
				let old_dim = *dim;
				// The axis zoom factor tells us what portion of the axis
				// we need to show.
				*dim = (f32::from(*dim) * axis_zoom_factor) as u16;

				*pos += old_dim
					.checked_sub(*dim)
					.expect("zooming out should shrink the image")
					/ 2;
			}

			fn shrink_move_two_pass(
				zoom: &mut Zoom,
				dim: &mut u16,
				pos: &mut u16,
				zoom_factor: f32,
				axis_zoom_factor: f32
			) {
				// To detect if we're already at fit-screen, we perform a first
				// pass on `img_area` that emulates the last call to
				// `render_zoomed` by subtracting from the `zoom`'s level. This
				// holds because the `img_area` that gets passed is always the
				// same.
				let mut first_pass_dim = *dim;
				let mut first_pass_pos = *pos;
				let mut first_pass_zoom = *zoom;

				if first_pass_zoom.level.is_negative() {
					first_pass_zoom.step_in();
				}
				let first_pass_zoom_factor = first_pass_zoom.factor();
				shrink_move_page(
					&mut first_pass_dim,
					&mut first_pass_pos,
					first_pass_zoom_factor.max(1.0 / axis_zoom_factor)
				);

				log::debug!("first_pass_dim: {first_pass_dim}, first_pass_pos: {first_pass_pos}");
				// vertical scroll / tall image. zooming out means decreasing
				// the width of the page area
				// use `max` to disallow zooming out past fit-screen
				shrink_move_page(dim, pos, zoom_factor.max(1.0 / axis_zoom_factor));

				log::debug!("new dim: {dim}, new pos: {pos}");
				// The moment the image area is left unmodified, we've hit
				// fit-screen and the zoom level ought be normalized.
				if first_pass_dim == *dim && first_pass_pos == *pos {
					zoom.step_in();
				}
			}

			let (dim, pos, axis_zoom_factor) = if img_page_w_ratio < img_page_h_ratio {
				(&mut img_area.width, &mut img_area.x, img_page_h_ratio)
			} else {
				// horizontal scroll / wide image. zooming out means decreasing
				// the height of the page area
				(&mut img_area.height, &mut img_area.y, img_page_w_ratio)
			};
			shrink_move_two_pass(zoom, dim, pos, zoom_factor, axis_zoom_factor);
		}
		log::debug!("after adjustment, page area is {img_area:#?}");

		// Crop the image such that in the end, the aspect ratio of the section
		// is the same as that of the page area. This effectively performs the
		// conversion to fill-screen.
		// Note that this only works because cell_w, cell_h is in fit-screen
		// format, i.e. the cell size and the page area already share at
		// least one dimension.
		{
			let page_area_w = f32::from(img_area.width);
			let page_area_h = f32::from(img_area.height);

			// how many pages the image is wide/high
			// Note that this is not the same as during the
			// zoom-out calculation, since it changed the page
			// dimensions.
			let img_page_w_ratio = img_section_w / page_area_w;
			let img_page_h_ratio = img_section_h / page_area_h;

			if img_page_w_ratio < img_page_h_ratio {
				img_section_h = page_area_h * img_page_w_ratio;
			} else {
				img_section_w = page_area_w * img_page_h_ratio;
			}
		}

		let width = (img_section_w * f32::from(font_size.width)) as u32;
		let height = (img_section_h * f32::from(font_size.height)) as u32;

		zoom.cell_pan_from_left = zoom
			.cell_pan_from_left
			.min(img_cell_w.saturating_sub(img_section_w.ceil() as u16));
		zoom.cell_pan_from_top = zoom
			.cell_pan_from_top
			.min(img_cell_h.saturating_sub(img_section_h.ceil() as u16));

		KittyDisplay::DisplayImages(vec![KittyReadyToDisplay {
			img,
			page_num,
			pos: Position {
				x: img_area.x,
				y: img_area.y
			},
			display_loc: DisplayLocation {
				x: u32::from(zoom.cell_pan_from_left) * u32::from(font_size.width),
				y: u32::from(zoom.cell_pan_from_top) * u32::from(font_size.height),
				width,
				height,
				columns: img_area.width,
				rows: img_area.height,
				..DisplayLocation::default()
			}
		}])
	}

	#[must_use]
	pub fn render<'s>(
		&'s mut self,
		frame: &mut Frame<'_>,
		full_layout: &RenderLayout,
		font_size: FontSize
	) -> KittyDisplay<'s> {
		if self.popup.is_some() {
			self.render_fuzzy_popup(frame);
			return KittyDisplay::ClearImages;
		}

		if self.showing_help_msg {
			self.render_help_msg(frame);
			return KittyDisplay::ClearImages;
		}

		if let Some(t_and_b) = full_layout.top_and_bottom {
			Self::render_top_and_bottom(
				t_and_b,
				self.page,
				&self.rendered,
				&self.name,
				frame,
				&self.bottom_msg
			);
		}

		let mut img_area = full_layout.page_area;

		let size = frame.area();
		if size == self.last_render.rect {
			// If we haven't resized (and haven't used the Rect as a way to mark that we need to
			// resize this time), then go through every element in the buffer where any Image would
			// be written and set to skip it so that ratatui doesn't spend a lot of time diffing it
			// each re-render
			frame.render_widget(Skip, img_area);
			return KittyDisplay::NoChange;
		}

		if let Some(ref mut zoom) = self.zoom {
			// yes this is ugly and I hate it. it's due to the limitations that currently exist
			// in the borrow checker. Once `-Zpolonius=next` is stabilized, we can rework this
			// to look like what we expect.
			// See https://github.com/rust-lang/rfcs/blob/master/text/2094-nll.md#problem-case-3-conditional-control-flow-across-functions
			// You can also rewrite this to just if an `if let` and run it under
			// `RUSTFLAGS="-Zpolonius=next"` and see that it works
			if self
				.rendered
				.get(self.page)
				.and_then(|r| r.img.as_ref())
				.is_some_and(|c| matches!(c, ConvertedImage::Kitty { .. }))
			{
				let Some(ConvertedImage::Kitty {
					ref mut img,
					cell_w,
					cell_h
				}) = self.rendered[self.page].img
				else {
					unreachable!()
				};

				self.last_render = LastRender {
					rect: size,
					pages_shown: 1,
					unused_width: 0
				};
				return Self::render_zoomed(
					img_area, font_size, zoom, img, self.page, cell_w, cell_h
				);
			}
		}

		// here we calculate how many pages can fit in the available area.
		let mut test_area_w = img_area.width;
		// go through our pages, starting at the first one we want to view
		let mut page_sizes = self
			.rendered
			.get_mut(self.page..)
			.unwrap_or(&mut [])
			.iter_mut()
			// and get this to represent a count of how many we're looking at so far to render
			.enumerate()
			// and only take as many as are ready to be rendered
			.take_while(|(idx, page)| {
				let mut take = page.img.is_some();
				if let Some(max) = self.page_constraints.max_wide {
					take &= *idx < max.get();
				}
				take
			})
			// and map it to their width (in cells on the terminal, not pixels)
			.filter_map(|(_, page)| {
				page.img.as_mut().map(|img| {
					let (w, h) = img.w_h();
					(w, h, img)
				})
			})
			// and then take them as long as they won't overflow the available area.
			.take_while(|(width, _, _)| match test_area_w.checked_sub(*width) {
				Some(new_val) => {
					test_area_w = new_val;
					true
				}
				None => false
			})
			.collect::<Vec<_>>();

		if self.page_constraints.r_to_l {
			page_sizes.reverse();
		}

		if page_sizes.is_empty() {
			// If none are ready to render, just show the loading thing
			Self::render_loading_in(frame, img_area);
			KittyDisplay::ClearImages
		} else {
			execute!(stdout(), BeginSynchronizedUpdate).unwrap();

			let total_width = page_sizes.iter().map(|(w, _, _)| w).sum::<u16>();

			self.last_render.pages_shown = page_sizes.len();

			let unused_width = img_area.width - total_width;
			self.last_render.unused_width = unused_width;
			img_area.x += unused_width / 2;

			if let Some(total_height) = page_sizes.iter().map(|(_, h, _)| h).max() {
				// This subtraction might sporadicly fail while shrinking the window.
				if let Some(unused_height) = img_area.height.checked_sub(*total_height) {
					img_area.y += unused_height / 2;
				}
			}

			let to_display = page_sizes
				.into_iter()
				.enumerate()
				.filter_map(|(idx, (width, _, img))| {
					let maybe_img =
						Self::render_single_page(frame, img, Rect { width, ..img_area });
					img_area.x += width;
					maybe_img.map(|(img, pos)| KittyReadyToDisplay {
						img,
						page_num: idx + self.page,
						pos,
						display_loc: DisplayLocation::default()
					})
				})
				.collect::<Vec<_>>();

			// we want to set this at the very end so it doesn't get set somewhere halfway through and
			// then the whole diffing thing messes it up
			self.last_render.rect = size;

			KittyDisplay::DisplayImages(to_display)
		}
	}

	fn render_single_page<'img>(
		frame: &mut Frame<'_>,
		page_img: &'img mut ConvertedImage,
		img_area: Rect
	) -> Option<(&'img mut MaybeTransferred, Position)> {
		match page_img {
			ConvertedImage::Generic(page_img) => {
				frame.render_widget(Image::new(page_img), img_area);
				None
			}
			ConvertedImage::Kitty {
				img,
				cell_h: _,
				cell_w: _
			} => Some((img, Position {
				x: img_area.x,
				y: img_area.y
			}))
		}
	}

	fn render_loading_in(frame: &mut Frame<'_>, area: Rect) {
		const LOADING_STR: &str = "Loading...";
		let inner_space =
			Layout::horizontal([Constraint::Length(const { LOADING_STR.len() as u16 })])
				.flex(Flex::Center)
				.split(area);

		let loading_span = Span::styled(LOADING_STR, Style::new().fg(Color::Cyan));

		frame.render_widget(loading_span, inner_space[0]);
	}

	fn change_page(&mut self, mut change: PageChange, amt: ChangeAmount) -> Option<InputAction> {
		let diff = match amt {
			ChangeAmount::Single => 1,
			ChangeAmount::WholeScreen => self.last_render.pages_shown
		};

		// This is a kinda weird way to switch around the controls for this sort of thing but it
		// allows it to be pretty centralized and avoids annoyingly duplicated match arms (since
		// we'd have to do `match key { 'h' if r_to_l | 'l' => {}}` and that doesn't play well with
		// `if` guards on match arms)
		if self.page_constraints.r_to_l {
			change = match change {
				PageChange::Next => PageChange::Prev,
				PageChange::Prev => PageChange::Next
			};
		}

		let old = self.page;
		match change {
			PageChange::Next =>
				self.set_page((self.page + diff).min(self.rendered.len().saturating_sub(1))),
			PageChange::Prev => self.set_page(self.page.saturating_sub(diff))
		}

		// Yes these conversions could wrap around if you have > isize::MAX pages, but we already
		// decided that you deserve to suffer if you have more than u32::MAX pages, so that's fine.
		match self.page as isize - old as isize {
			0 => None,
			_ => Some(InputAction::JumpingToPage(self.page))
		}
	}

	pub fn set_n_pages(&mut self, n_pages: usize) {
		fill_default(&mut self.rendered, n_pages);
		self.text_index.reset(n_pages);
		self.page = if n_pages > 0 {
			self.page.min(n_pages - 1)
		} else {
			0
		};
		self.history.clamp(n_pages);
		if self.resumed_from_saved {
			self.resumed_from_saved = false;
			if self.page > 0 {
				self.set_msg(MessageSetting::Some(BottomMessage::Resumed(self.page + 1)));
			}
		}
		if self.popup.is_some() {
			self.rebuild_popup_results(false);
		}
	}

	#[must_use]
	pub fn pages_shown(&self) -> usize {
		self.last_render.pages_shown.max(1)
	}

	pub fn jump_to_page_remote(&mut self, page: usize) -> usize {
		self.popup = None;
		self.showing_help_msg = false;
		let target = if self.rendered.is_empty() {
			page
		} else {
			page.min(self.rendered.len() - 1)
		};
		self.set_page(target);
		self.last_render.rect = Rect::default();
		target
	}

	pub fn start_search_remote(&mut self, term: String) {
		self.popup = None;
		self.showing_help_msg = false;
		if term.is_empty() {
			self.set_msg(MessageSetting::Reset);
		} else {
			self.set_msg(MessageSetting::Some(BottomMessage::SearchResults(term)));
		}
		for img in &mut self.rendered {
			img.num_results = None;
		}
		self.last_render.rect = Rect::default();
	}

	pub fn mark_needs_redraw(&mut self) {
		self.last_render.rect = Rect::default();
	}

	#[must_use]
	pub const fn is_kitty(&self) -> bool {
		self.is_kitty
	}

	pub fn set_toc(&mut self, toc: Vec<TocEntry>) {
		self.toc = toc;
		if self.popup.is_some() {
			self.rebuild_popup_results(true);
		}
	}

	pub fn add_page_lines_batch(&mut self, batch: Vec<PageText>) -> bool {
		for page_text in batch {
			if let Some(slot) = self.text_index.pages.get_mut(page_text.page_num) {
				if slot.is_none() {
					self.text_index.indexed_count += 1;
				}
				*slot = Some(page_text.lines);
			}
		}

		if self.popup.is_some() {
			self.rebuild_popup_results(false);
			true
		} else {
			false
		}
	}

	pub fn page_ready(&mut self, img: ConvertedImage, page_num: usize, num_results: usize) {
		// If this new image woulda fit within the available space on the last render AND it's
		// within the range where it might've been rendered with the last shown pages, then reset
		// the last rect marker so that all images are forced to redraw on next render and this one
		// is drawn with them
		let span = self
			.page_constraints
			.max_wide
			.map_or(self.last_render.pages_shown, NonZeroUsize::get)
			.max(self.last_render.pages_shown);
		if page_num >= self.page && page_num <= self.page + span {
			self.last_render.rect = Rect::default();
		} else {
			let img_w = img.w_h().0;
			if img_w <= self.last_render.unused_width {
				let num_fit = self.last_render.unused_width / img_w;
				if page_num >= self.page && (self.page + num_fit as usize) >= page_num {
					self.last_render.rect = Rect::default();
				}
			}
		}

		// We always just set this here because we handle reloading in the `set_n_pages` function.
		// If the document was reloaded, then It'll have the `set_n_pages` called to set the new
		// number of pages, so the vec will already be cleared
		self.rendered[page_num] = RenderedInfo {
			img: Some(img),
			num_results: Some(num_results)
		};
	}

	pub fn page_failed_display(&mut self, page_num: usize) {
		self.rendered[page_num].img = None;
	}

	pub fn got_num_results_on_page(&mut self, page_num: usize, num_results: usize) {
		self.rendered[page_num].num_results = Some(num_results);
	}

	pub fn render_top_and_bottom(
		(top_area, bottom_area): (Rect, Rect),
		page_num: usize,
		rendered: &[RenderedInfo],
		doc_name: &str,
		frame: &mut Frame<'_>,
		bottom_msg: &BottomMessage
	) {
		// use the extra space here to add some padding to the right side
		let page_nums_text = if rendered.is_empty() {
			String::new()
		} else {
			format!("{} / {} ", page_num + 1, rendered.len())
		};

		let top_block = Block::new()
			// use this first title to add a bit of padding to the left side
			.title_top(" ")
			.title_top(Span::styled(doc_name, Style::new().fg(Color::Cyan)))
			.title_top(
				Span::styled(&page_nums_text, Style::new().fg(Color::Cyan))
					.into_right_aligned_line()
			)
			.padding(Padding {
				bottom: 1,
				..Padding::default()
			})
			.borders(Borders::BOTTOM);

		frame.render_widget(top_block, top_area);

		let bottom_block = Block::new()
			.padding(Padding {
				top: 1,
				right: 2,
				left: 2,
				bottom: 0
			})
			.borders(Borders::TOP);
		let bottom_inside_block = bottom_block.inner(bottom_area);

		frame.render_widget(bottom_block, bottom_area);

		let rendered_str = if !rendered.is_empty() {
			format!(
				"Rendered: {}%",
				(rendered.iter().filter(|i| i.img.is_some()).count() * 100) / rendered.len()
			)
		} else {
			String::new()
		};
		let bottom_layout = Layout::horizontal([
			Constraint::Fill(1),
			Constraint::Length(rendered_str.len() as u16)
		])
		.split(bottom_inside_block);

		let rendered_span = Span::styled(&rendered_str, Style::new().fg(Color::Cyan));
		frame.render_widget(rendered_span, bottom_layout[1]);

		let (msg_str, color): (Cow<'_, str>, _) = match bottom_msg {
			BottomMessage::Help => ("?: Show help page".into(), Color::Blue),
			BottomMessage::Error(e) => (e.as_str().into(), Color::Red),
			BottomMessage::Input(input_state) => (
				match input_state {
					InputCommand::GoToPage(page) => format!("Go to: {page}"),
					InputCommand::Search(s) => format!("Search: {s}")
				}
				.into(),
				Color::Blue
			),
			BottomMessage::SearchResults(term) => {
				let num_found = rendered.iter().filter_map(|r| r.num_results).sum::<usize>();
				let num_searched =
					rendered.iter().filter(|r| r.num_results.is_some()).count() * 100;
				(
					format!(
						"Results for '{term}': {num_found} (searched: {}%)",
						num_searched / rendered.len()
					)
					.into(),
					Color::Blue
				)
			}
			BottomMessage::Reloaded => ("Document was reloaded!".into(), Color::Blue),
			BottomMessage::Resumed(page) => (format!("Resumed at page {page}").into(), Color::Blue),
			BottomMessage::Status(msg) => (msg.as_str().into(), Color::Blue)
		};

		let span = Span::styled(msg_str, Style::new().fg(color));
		frame.render_widget(span, bottom_layout[0]);
	}

	pub fn handle_event(&mut self, ev: &Event) -> Option<InputAction> {
		let can_zoom = self.is_kitty && self.zoom.is_some();

		match ev {
			Event::Key(key) => {
				if key.kind == KeyEventKind::Release {
					return None;
				}

				if self.popup.is_some() {
					return self.handle_popup_key(*key);
				}

				match key.code {
					KeyCode::Char('c' | 'C') if key.modifiers.contains(KeyModifiers::CONTROL) =>
						Some(InputAction::QuitApp),
					KeyCode::Char('p' | 'P')
						if key.modifiers.intersects(
							KeyModifiers::SUPER
								| KeyModifiers::META
								| KeyModifiers::HYPER
								| KeyModifiers::CONTROL
						) =>
						Some(InputAction::OpenFilePicker),
					KeyCode::Char('o' | 'O')
						if key.modifiers.intersects(
							KeyModifiers::SUPER | KeyModifiers::META | KeyModifiers::HYPER
						) =>
						Some(InputAction::OpenFilePicker),
					KeyCode::Char('e' | 'E')
						if key.modifiers.intersects(
							KeyModifiers::SUPER
								| KeyModifiers::META
								| KeyModifiers::HYPER
								| KeyModifiers::CONTROL
								| KeyModifiers::ALT
						) =>
						Some(self.open_popup(PopupMode::Contents)),
					KeyCode::Char('f' | 'F')
						if key.modifiers.intersects(
							KeyModifiers::SUPER
								| KeyModifiers::META
								| KeyModifiers::HYPER
								| KeyModifiers::CONTROL
						) =>
						Some(self.open_popup(PopupMode::FullText)),
					KeyCode::Char('[')
						if key.modifiers.intersects(
							KeyModifiers::SUPER
								| KeyModifiers::META
								| KeyModifiers::HYPER
								| KeyModifiers::ALT
						) =>
						self.go_back(),
					KeyCode::Char(']')
						if key.modifiers.intersects(
							KeyModifiers::SUPER
								| KeyModifiers::META
								| KeyModifiers::HYPER
								| KeyModifiers::ALT
								| KeyModifiers::CONTROL
						) =>
						self.go_forward(),
					KeyCode::Char('o' | 'O') if key.modifiers.contains(KeyModifiers::CONTROL) =>
						self.go_back(),
					KeyCode::Char('i' | 'I') if key.modifiers.contains(KeyModifiers::CONTROL) =>
						self.go_forward(),
					KeyCode::Char(c)
						if let BottomMessage::Input(InputCommand::Search(ref mut term)) =
							self.bottom_msg =>
					{
						term.push(c);
						InputAction::Redraw.into()
					}
					KeyCode::Char(c)
						if let BottomMessage::Input(InputCommand::GoToPage(_)) =
							self.bottom_msg && matches!(c, 'g' if self.is_kitty) =>
					{
						self.set_msg(MessageSetting::Pop);
						self.update_zoom(Zoom::pan_bottom)
					}
					KeyCode::Char(c)
						if let BottomMessage::Input(InputCommand::GoToPage(ref mut page)) =
							self.bottom_msg =>
						c.to_digit(10).map(|input_num| {
							*page = (*page * 10) + input_num as usize;
							InputAction::Redraw
						}),
					KeyCode::Char(c) => match c {
						'e' => Some(self.open_popup(PopupMode::Contents)),
						'[' => self.go_back(),
						']' => self.go_forward(),
						'l' => self.change_page(PageChange::Next, ChangeAmount::Single),
						'j' => self.change_page(PageChange::Next, ChangeAmount::WholeScreen),
						'h' => self.change_page(PageChange::Prev, ChangeAmount::Single),
						'k' => self.change_page(PageChange::Prev, ChangeAmount::WholeScreen),
						'q' => Some(InputAction::QuitApp),
						'g' => {
							self.set_msg(MessageSetting::Some(BottomMessage::Input(
								InputCommand::GoToPage(0)
							)));
							Some(InputAction::Redraw)
						}
						'/' => {
							self.set_msg(MessageSetting::Some(BottomMessage::Input(
								InputCommand::Search(String::new())
							)));
							Some(InputAction::Redraw)
						}
						'i' => Some(InputAction::Invert),
						'?' => {
							self.showing_help_msg = true;
							Some(InputAction::Redraw)
						}
						'f' => Some(InputAction::Fullscreen),
						// TODO: If we can't find one, then maybe like block until we've verified
						// all the pages have been checked?
						'n' if self.page < self.rendered.len().saturating_sub(1) => self.rendered
							[(self.page + 1)..]
							.iter()
							.enumerate()
							.find_map(|(idx, p)| {
								p.num_results
									.is_some_and(|num| num > 0)
									.then_some(self.page + 1 + idx)
							})
							.map(|next_page| {
								self.set_page(next_page);
								InputAction::JumpingToPage(next_page)
							}),
						'N' if self.page > 0 => self.rendered[..(self.page)]
							.iter()
							.rev()
							.enumerate()
							.find_map(|(idx, p)| {
								p.num_results
									.is_some_and(|num| num > 0)
									.then_some(self.page - (idx + 1))
							})
							.map(|prev_page| {
								self.set_page(prev_page);
								InputAction::JumpingToPage(prev_page)
							}),
						'z' if key.modifiers.contains(KeyModifiers::CONTROL) => {
							// [todo] better error handling here?

							let mut backend = stdout();
							if keyboard_enhancement_enabled() {
								_ = execute!(&mut backend, PopKeyboardEnhancementFlags);
							}
							execute!(
								&mut backend,
								LeaveAlternateScreen,
								crossterm::cursor::Show,
								crossterm::event::DisableMouseCapture
							)
							.unwrap();
							disable_raw_mode().unwrap();

							#[cfg(unix)]
							{
								// This process will hang after the SIGSTOP call until we get
								// foregrounded again by something else, at which point we need to
								// re-setup everything so that it all gets drawn again.
								nix::sys::signal::kill(
									nix::unistd::Pid::this(),
									nix::sys::signal::Signal::SIGSTOP
								)
								.unwrap();
							}

							enable_raw_mode().unwrap();
							execute!(
								&mut backend,
								EnterAlternateScreen,
								crossterm::cursor::Hide,
								crossterm::event::EnableMouseCapture
							)
							.unwrap();
							if keyboard_enhancement_enabled() {
								_ = execute!(
									&mut backend,
									PushKeyboardEnhancementFlags(
										KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
									)
								);
							}

							self.last_render.rect = Rect::default();
							Some(InputAction::Redraw)
						}
						'z' if self.is_kitty => {
							let (zoom, f_or_f) = match self.zoom {
								None => (Some(Zoom::default()), FitOrFill::Fill),
								Some(_) => (None, FitOrFill::Fit)
							};
							self.zoom = zoom;
							self.last_render.rect = Rect::default();
							Some(InputAction::SwitchRenderZoom(f_or_f))
						}
						'o' if can_zoom => self.update_zoom(Zoom::step_in),
						'p' | 'o' => Some(InputAction::OpenFilePicker),
						'O' if can_zoom => self.update_zoom(Zoom::step_out),
						'L' if can_zoom => self.update_zoom(|z| z.pan(Direction::Right)),
						'H' if can_zoom => self.update_zoom(|z| z.pan(Direction::Left)),
						'J' if can_zoom => self.update_zoom(|z| z.pan(Direction::Down)),
						'K' if can_zoom => self.update_zoom(|z| z.pan(Direction::Up)),
						'G' if can_zoom => self.update_zoom(Zoom::pan_top),
						'0' if can_zoom => self.update_zoom(Zoom::pan_left),
						'$' if can_zoom => self.update_zoom(Zoom::pan_right),
						'm' => Some(self.cycle_max_wide()),
						'1' => Some(self.set_max_wide(NonZeroUsize::new(1))),
						'2' => Some(self.set_max_wide(NonZeroUsize::new(2))),
						'3' => Some(self.set_max_wide(NonZeroUsize::new(3))),
						'0' => Some(self.set_max_wide(None)),
						'r' => Some(InputAction::Rotate),
						_ => None
					},
					KeyCode::Backspace
						if let BottomMessage::Input(InputCommand::Search(ref mut term)) =
							self.bottom_msg =>
					{
						term.pop();
						InputAction::Redraw.into()
					}
					KeyCode::Right => self.change_page(PageChange::Next, ChangeAmount::Single),
					KeyCode::Down | KeyCode::PageDown =>
						self.change_page(PageChange::Next, ChangeAmount::WholeScreen),
					KeyCode::Left => self.change_page(PageChange::Prev, ChangeAmount::Single),
					KeyCode::Up | KeyCode::PageUp =>
						self.change_page(PageChange::Prev, ChangeAmount::WholeScreen),
					KeyCode::Esc => match (self.showing_help_msg, &self.bottom_msg) {
						(false, BottomMessage::Help) => Some(InputAction::QuitApp),
						_ => {
							// When we hit escape, we just want to pop off the current message and
							// show the underlying one.
							self.set_msg(MessageSetting::Pop);
							Some(InputAction::Redraw)
						}
					},
					KeyCode::Enter => {
						let mut default = BottomMessage::default();
						std::mem::swap(&mut self.bottom_msg, &mut default);
						let BottomMessage::Input(ref cmd) = default else {
							std::mem::swap(&mut self.bottom_msg, &mut default);
							return None;
						};

						match cmd {
							// Only forward the command if it's within range
							InputCommand::GoToPage(page) => {
								// We need to subtract 1 b/c they're tracked internally as
								// 0-indexed but input and displayed as 1-indexed
								let zero_page = page.saturating_sub(1);
								let rendered_len = self.rendered.len();

								if zero_page < rendered_len {
									self.set_page(zero_page);
									Some(InputAction::JumpingToPage(zero_page))
								} else {
									self.set_msg(MessageSetting::Some(BottomMessage::Error(
										format!(
											"Cannot jump to page {page}; there are only {rendered_len} pages in the document"
										)
									)));
									Some(InputAction::Redraw)
								}
							}
							InputCommand::Search(term) => {
								let term = term.clone();

								// We only want to show search results if there would actually be
								// data to show
								if !term.is_empty() {
									self.set_msg(MessageSetting::Some(
										BottomMessage::SearchResults(term.clone())
									));
								} else {
									// else, if it's not empty, we just want to reset the bottom
									// area to show the default data; we don't want it to like show
									// the data from a previous search
									self.set_msg(MessageSetting::Reset);
								}

								// Reset all the search results
								for img in &mut self.rendered {
									img.num_results = None;
								}
								// but we still want to tell the rest of the system that we set the
								// search term to '' so that they can re-render the pages wthout
								// the highlighting
								Some(InputAction::Search(term))
							}
						}
					}
					_ => None
				}
			}
			Event::Mouse(mouse) => {
				if self.popup.is_some() {
					return match mouse.kind {
						MouseEventKind::ScrollUp => {
							self.move_popup_selection(-1);
							Some(InputAction::Redraw)
						}
						MouseEventKind::ScrollDown => {
							self.move_popup_selection(1);
							Some(InputAction::Redraw)
						}
						_ => None
					};
				}

				let mut handle_scroll = |mut direction: Direction| {
					if can_zoom {
						if mouse.modifiers.contains(KeyModifiers::CONTROL) {
							match direction {
								Direction::Up => self.update_zoom(Zoom::step_in),
								Direction::Down => self.update_zoom(Zoom::step_out),
								_ => None
							}
						} else {
							if mouse.modifiers.contains(KeyModifiers::SHIFT) {
								direction = direction.flip_mouse_xy();
							}
							self.update_zoom(|z| z.pan(direction))
						}
					} else {
						let (change, amount) = match direction {
							Direction::Right => (PageChange::Next, ChangeAmount::Single),
							Direction::Down => (PageChange::Next, ChangeAmount::WholeScreen),
							Direction::Left => (PageChange::Prev, ChangeAmount::Single),
							Direction::Up => (PageChange::Prev, ChangeAmount::WholeScreen)
						};
						self.change_page(change, amount)
					}
				};
				match mouse.kind {
					MouseEventKind::ScrollRight => handle_scroll(Direction::Right),
					MouseEventKind::ScrollDown => handle_scroll(Direction::Down),
					MouseEventKind::ScrollLeft => handle_scroll(Direction::Left),
					MouseEventKind::ScrollUp => handle_scroll(Direction::Up),
					_ => None
				}
			}
			Event::Resize(_, _) => Some(InputAction::Redraw),
			_ => None
		}
	}

	// I want this to always return an option 'cause I just use it to return from `Self::handle_event`
	#[expect(clippy::unnecessary_wraps)]
	fn update_zoom(&mut self, f: impl FnOnce(&mut Zoom)) -> Option<InputAction> {
		if let Some(z) = &mut self.zoom {
			f(z);
		}
		self.last_render.rect = Rect::default();
		Some(InputAction::Redraw)
	}

	pub fn show_error(&mut self, err: RenderError) {
		self.set_msg(MessageSetting::Some(BottomMessage::Error(match err {
			RenderError::Notify(e) => format!("Auto-reload failed: {e}"),
			RenderError::Doc(e) => format!("Couldn't process document: {e}"),
			RenderError::Converting(e) => format!("Couldn't convert page after rendering: {e}")
		})));
	}

	fn set_page(&mut self, page: usize) {
		if page != self.page {
			let old = self.page;
			self.history.record(old);
			self.set_page_without_history(page);
		}
	}

	fn set_page_without_history(&mut self, page: usize) {
		if page != self.page {
			// mark that we need to re-render the images
			self.last_render.rect = Rect::default();
			self.page = page;
			if matches!(
				self.bottom_msg,
				BottomMessage::Resumed(_) | BottomMessage::Status(_)
			) {
				self.set_msg(MessageSetting::Pop);
			}
		}
	}

	fn set_max_wide(&mut self, max_wide: Option<NonZeroUsize>) -> InputAction {
		self.zoom = None;
		self.page_constraints.max_wide = max_wide;
		self.last_render.rect = Rect::default();
		let msg = match max_wide.map(NonZeroUsize::get) {
			None => "Layout: auto pages side-by-side".into(),
			Some(1) => "Layout: 1 page".into(),
			Some(n) => format!("Layout: {n} pages side-by-side")
		};
		self.set_msg(MessageSetting::Some(BottomMessage::Status(msg)));
		InputAction::SetMaxWide(max_wide)
	}

	fn cycle_max_wide(&mut self) -> InputAction {
		let next = match self.page_constraints.max_wide.map(NonZeroUsize::get) {
			Some(1) => NonZeroUsize::new(2),
			Some(2) => NonZeroUsize::new(3),
			Some(3) => None,
			None | Some(_) => NonZeroUsize::new(1)
		};
		self.set_max_wide(next)
	}

	fn go_back(&mut self) -> Option<InputAction> {
		let target = self.history.back(self.page)?;
		self.set_page_without_history(target);
		Some(InputAction::JumpingToPage(target))
	}

	fn go_forward(&mut self) -> Option<InputAction> {
		let target = self.history.forward(self.page)?;
		self.set_page_without_history(target);
		Some(InputAction::JumpingToPage(target))
	}

	// We have `msg` as optional so that if they reset it to none, it'll replace it with
	// `prev_msg`, but if they reset it to something else, it'll put the current thing in prev_msg
	pub fn set_msg(&mut self, msg: MessageSetting) {
		match msg {
			MessageSetting::Some(mut msg) => {
				std::mem::swap(&mut self.bottom_msg, &mut msg);
				self.prev_msg = Some(msg);
			}
			MessageSetting::Default => self.set_msg(MessageSetting::Some(BottomMessage::default())),
			MessageSetting::Reset => {
				self.prev_msg = None;
				self.bottom_msg = BottomMessage::default();
			}
			MessageSetting::Pop =>
				if self.showing_help_msg {
					self.last_render.rect = Rect::default();
					self.showing_help_msg = false;
				} else {
					self.bottom_msg = self.prev_msg.take().unwrap_or_default();
				},
		}
	}

	pub fn render_help_msg(&self, frame: &mut Frame<'_>) {
		let frame_area = frame.area();
		frame.render_widget(Clear, frame_area);

		let block = Block::new()
			.title("Help")
			.padding(Padding::proportional(1))
			.borders(Borders::ALL)
			.border_set(border::ROUNDED)
			.border_style(Color::Blue);

		let help_sections = [
			Text::from(HELP_PAGE),
			// just some spacing
			Text::from(""),
			if self.is_kitty {
				Text::from(KITTY_HELP)
			} else {
				Text::from("Not using kitty, kitty-specific keybindings hidden")
					.style(Color::DarkGray)
			}
		];

		let max_w: u16 = help_sections
			.iter()
			.flat_map(|section| section.lines.as_slice())
			// We don't really need full unicode-width since we're using all ascii for the help
			// pages, but this is the function they give us.
			.map(Line::width)
			.max()
			.unwrap_or_default()
			.try_into()
			.expect("Every help text line must be shorter than u16::MAX");

		let layout = Layout::horizontal([
			Constraint::Fill(1),
			Constraint::Length(max_w + 6),
			Constraint::Fill(1)
		])
		.split(frame_area);

		let block_area = Layout::vertical([
			Constraint::Fill(1),
			Constraint::Length(
				u16::try_from(help_sections.iter().map(|s| s.lines.len()).sum::<usize>()).unwrap()
					+ 4
			),
			Constraint::Fill(1)
		])
		.split(layout[1]);

		let mut block_inner = block.inner(block_area[1]);

		frame.render_widget(block, block_area[1]);

		for section in help_sections {
			let section_lines = section.lines.len();
			let span = Paragraph::new(section).wrap(Wrap { trim: false });
			frame.render_widget(span, block_inner);
			block_inner.y += u16::try_from(section_lines).unwrap();
		}
	}

	fn open_popup(&mut self, mode: PopupMode) -> InputAction {
		self.showing_help_msg = false;
		self.popup = Some(FuzzyPopup {
			mode,
			query: String::new(),
			selected: 0,
			scroll_offset: 0,
			results: Vec::new()
		});
		self.rebuild_popup_results(true);

		let needs_index = !self.text_index.requested
			&& !self.text_index.is_complete()
			&& (mode == PopupMode::FullText || self.toc.is_empty());
		if needs_index {
			self.text_index.requested = true;
			InputAction::RequestTextIndex
		} else {
			InputAction::Redraw
		}
	}

	fn close_popup(&mut self) {
		self.popup = None;
		self.last_render.rect = Rect::default();
	}

	fn move_popup_selection(&mut self, delta: isize) {
		let Some(popup) = self.popup.as_mut() else {
			return;
		};
		if popup.results.is_empty() {
			popup.selected = 0;
			popup.scroll_offset = 0;
			return;
		}
		let max_idx = popup.results.len() - 1;
		popup.selected = if delta < 0 {
			popup.selected.saturating_sub(delta.unsigned_abs())
		} else {
			popup.selected.saturating_add(delta as usize).min(max_idx)
		};
	}

	fn handle_popup_key(&mut self, key: KeyEvent) -> Option<InputAction> {
		let has_cmd_or_ctrl = key.modifiers.intersects(
			KeyModifiers::SUPER | KeyModifiers::META | KeyModifiers::HYPER | KeyModifiers::CONTROL
		);

		match key.code {
			KeyCode::Char('c' | 'C') if key.modifiers.contains(KeyModifiers::CONTROL) => {
				self.close_popup();
				Some(InputAction::Redraw)
			}
			KeyCode::Esc => {
				self.close_popup();
				Some(InputAction::Redraw)
			}
			KeyCode::Char('e' | 'E')
				if key.modifiers.intersects(
					KeyModifiers::SUPER
						| KeyModifiers::META
						| KeyModifiers::HYPER
						| KeyModifiers::CONTROL
						| KeyModifiers::ALT
				) =>
			{
				self.close_popup();
				Some(InputAction::Redraw)
			}
			KeyCode::Char('f' | 'F') if has_cmd_or_ctrl => {
				let already_fulltext = self
					.popup
					.as_ref()
					.is_some_and(|p| p.mode == PopupMode::FullText);
				if already_fulltext {
					self.close_popup();
					Some(InputAction::Redraw)
				} else {
					Some(self.switch_popup_mode(PopupMode::FullText))
				}
			}
			KeyCode::Tab | KeyCode::BackTab => {
				let next_mode = match self.popup.as_ref().map(|p| p.mode) {
					Some(PopupMode::Contents) => PopupMode::FullText,
					_ => PopupMode::Contents
				};
				Some(self.switch_popup_mode(next_mode))
			}
			KeyCode::Up => {
				self.move_popup_selection(-1);
				Some(InputAction::Redraw)
			}
			KeyCode::Down => {
				self.move_popup_selection(1);
				Some(InputAction::Redraw)
			}
			KeyCode::PageUp => {
				self.move_popup_selection(-10);
				Some(InputAction::Redraw)
			}
			KeyCode::PageDown => {
				self.move_popup_selection(10);
				Some(InputAction::Redraw)
			}
			KeyCode::Char('k' | 'p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
				self.move_popup_selection(-1);
				Some(InputAction::Redraw)
			}
			KeyCode::Char('j' | 'n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
				self.move_popup_selection(1);
				Some(InputAction::Redraw)
			}
			KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
				if let Some(popup) = self.popup.as_mut() {
					popup.query.clear();
					popup.selected = 0;
					popup.scroll_offset = 0;
				}
				self.rebuild_popup_results(true);
				Some(InputAction::Redraw)
			}
			KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
				if let Some(popup) = self.popup.as_mut() {
					let trimmed_len = popup.query.trim_end().len();
					popup.query.truncate(trimmed_len);
					if let Some(last_space) = popup.query.rfind(char::is_whitespace) {
						popup.query.truncate(last_space + 1);
					} else {
						popup.query.clear();
					}
					popup.selected = 0;
					popup.scroll_offset = 0;
				}
				self.rebuild_popup_results(false);
				Some(InputAction::Redraw)
			}
			KeyCode::Backspace => {
				let changed = self
					.popup
					.as_mut()
					.is_some_and(|p| p.query.pop().is_some());
				if changed {
					if let Some(popup) = self.popup.as_mut() {
						popup.selected = 0;
						popup.scroll_offset = 0;
					}
					self.rebuild_popup_results(false);
				}
				Some(InputAction::Redraw)
			}
			KeyCode::Enter => {
				let chosen = self.popup.as_ref().and_then(|p| {
					let item = p.results.get(p.selected)?;
					Some((p.mode, p.query.trim().to_owned(), item.page))
				});
				self.close_popup();
				let Some((mode, term, target_page)) = chosen else {
					return Some(InputAction::Redraw);
				};

				self.set_page(target_page);
				if mode == PopupMode::FullText && !term.is_empty() {
					self.set_msg(MessageSetting::Some(BottomMessage::SearchResults(
						term.clone()
					)));
					for img in &mut self.rendered {
						img.num_results = None;
					}
					Some(InputAction::JumpAndSearch {
						page: target_page,
						term
					})
				} else {
					Some(InputAction::JumpingToPage(target_page))
				}
			}
			KeyCode::Char(c)
				if !key.modifiers.intersects(
					KeyModifiers::CONTROL | KeyModifiers::SUPER | KeyModifiers::ALT
				) =>
			{
				if let Some(popup) = self.popup.as_mut() {
					popup.query.push(c);
					popup.selected = 0;
					popup.scroll_offset = 0;
				}
				self.rebuild_popup_results(false);
				Some(InputAction::Redraw)
			}
			_ => None
		}
	}

	fn switch_popup_mode(&mut self, mode: PopupMode) -> InputAction {
		if let Some(popup) = self.popup.as_mut() {
			popup.mode = mode;
			popup.selected = 0;
			popup.scroll_offset = 0;
		}
		self.rebuild_popup_results(true);

		if !self.text_index.requested && !self.text_index.is_complete() {
			self.text_index.requested = true;
			InputAction::RequestTextIndex
		} else {
			InputAction::Redraw
		}
	}

	fn rebuild_popup_results(&mut self, select_current_page: bool) {
		let Some(popup) = self.popup.as_mut() else {
			return;
		};

		let query = popup.query.trim();
		let mut items = Vec::new();

		match popup.mode {
			PopupMode::Contents => {
				if !self.toc.is_empty() {
					for entry in &self.toc {
						if let Some(m) = fuzzy::fuzzy_match_title(query, &entry.title) {
							items.push(PopupItem {
								page: entry.page,
								depth: entry.depth,
								text: entry.title.clone(),
								score: m.score,
								matched_indices: m.matched_indices
							});
						}
					}
				} else {
					for (page_num, maybe_lines) in self.text_index.pages.iter().enumerate() {
						let heading = maybe_lines
							.as_deref()
							.and_then(|lines| lines.first())
							.cloned()
							.unwrap_or_else(|| format!("Page {}", page_num + 1));
						if let Some(m) = fuzzy::fuzzy_match_title(query, &heading) {
							items.push(PopupItem {
								page: page_num,
								depth: 0,
								text: heading,
								score: m.score,
								matched_indices: m.matched_indices
							});
						}
					}
				}

				if !query.is_empty() {
					items.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.page.cmp(&b.page)));
				}
			}
			PopupMode::FullText => {
				if !query.is_empty() {
					for (page_num, maybe_lines) in self.text_index.pages.iter().enumerate() {
						let Some(lines) = maybe_lines.as_deref() else {
							continue;
						};
						for line in lines {
							if let Some(m) = fuzzy::fuzzy_match_line(query, line) {
								items.push(PopupItem {
									page: page_num,
									depth: 0,
									text: line.clone(),
									score: m.score,
									matched_indices: m.matched_indices
								});
							}
						}
					}
					items.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.page.cmp(&b.page)));
					items.truncate(MAX_FULLTEXT_RESULTS);
				}
			}
		}

		popup.results = items;

		if popup.results.is_empty() {
			popup.selected = 0;
			popup.scroll_offset = 0;
		} else if select_current_page && popup.mode == PopupMode::Contents && query.is_empty() {
			// Pre-select the section matching or immediately preceding the current page.
			let best_idx = popup
				.results
				.iter()
				.enumerate()
				.rev()
				.find(|(_, item)| item.page <= self.page)
				.map_or(0, |(idx, _)| idx);
			popup.selected = best_idx;
		} else if popup.selected >= popup.results.len() {
			popup.selected = popup.results.len() - 1;
		}
	}

	fn render_fuzzy_popup(&mut self, frame: &mut Frame<'_>) {
		let frame_area = frame.area();
		frame.render_widget(Clear, frame_area);

		let Some(popup) = self.popup.as_mut() else {
			return;
		};

		let popup_w = ((u32::from(frame_area.width) * 4) / 5)
			.clamp(40, 120)
			.min(u32::from(frame_area.width)) as u16;
		let popup_h = ((u32::from(frame_area.height) * 4) / 5)
			.clamp(12, 40)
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
		let popup_area = vert[1];

		let (contents_label, fulltext_label) = match popup.mode {
			PopupMode::Contents => (
				Span::styled(
					" [Contents] ",
					Style::new().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD)
				),
				Span::styled("  Full PDF  ", Style::new().fg(Color::DarkGray))
			),
			PopupMode::FullText => (
				Span::styled("  Contents  ", Style::new().fg(Color::DarkGray)),
				Span::styled(
					" [Full PDF] ",
					Style::new().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD)
				)
			)
		};

		let outer_block = Block::new()
			.title_top(Line::from(vec![
				Span::raw(" "),
				contents_label,
				Span::raw(" "),
				fulltext_label,
				Span::raw(" ")
			]))
			.title_bottom(
				Line::from(Span::styled(
					" Tab: switch mode • ↑/↓: select • Enter: jump • Esc: close ",
					Style::new().fg(Color::DarkGray)
				))
				.centered()
			)
			.borders(Borders::ALL)
			.border_set(border::ROUNDED)
			.border_style(Style::new().fg(Color::Blue))
			.padding(Padding::horizontal(1));

		let inner = outer_block.inner(popup_area);
		frame.render_widget(outer_block, popup_area);

		let sections = Layout::vertical([
			Constraint::Length(3),
			Constraint::Fill(1),
			Constraint::Length(1)
		])
		.split(inner);

		let total_pages = self.text_index.pages.len();
		let indexing_status = if total_pages > 0 && !self.text_index.is_complete() {
			format!(
				" Indexing {}% ",
				(self.text_index.indexed_count * 100) / total_pages
			)
		} else {
			String::new()
		};

		let search_title = match popup.mode {
			PopupMode::Contents if !self.toc.is_empty() => " Fuzzy Filter Contents ",
			PopupMode::Contents => " Fuzzy Filter Pages (no PDF outline) ",
			PopupMode::FullText => " Fuzzy Search Whole PDF "
		};

		let mut input_block = Block::new()
			.title_top(Span::styled(search_title, Style::new().fg(Color::Cyan)))
			.borders(Borders::ALL)
			.border_set(border::ROUNDED)
			.border_style(Style::new().fg(Color::Cyan));
		if !indexing_status.is_empty() {
			input_block = input_block.title_top(
				Span::styled(indexing_status, Style::new().fg(Color::Yellow))
					.into_right_aligned_line()
			);
		}

		let input_line = Line::from(vec![
			Span::styled(" > ", Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
			Span::raw(popup.query.as_str()),
			Span::styled("█", Style::new().fg(Color::Cyan))
		]);
		frame.render_widget(Paragraph::new(input_line).block(input_block), sections[0]);

		let list_area = sections[1];
		let visible_rows = usize::from(list_area.height);

		if visible_rows > 0 {
			if popup.selected < popup.scroll_offset {
				popup.scroll_offset = popup.selected;
			} else if popup.selected >= popup.scroll_offset + visible_rows {
				popup.scroll_offset = popup.selected + 1 - visible_rows;
			}
		}

		if popup.results.is_empty() {
			let empty_msg = match popup.mode {
				PopupMode::FullText if popup.query.trim().is_empty() => format!(
					"Type to fuzzy-search across all {} pages (supports typos & multi-word queries).",
					self.rendered.len()
				),
				PopupMode::FullText if !self.text_index.is_complete() =>
					"Indexing PDF text... results will appear as pages finish indexing.".into(),
				_ => "No matches found.".into()
			};
			frame.render_widget(
				Paragraph::new(Span::styled(empty_msg, Style::new().fg(Color::DarkGray)))
					.wrap(Wrap { trim: true }),
				list_area
			);
		} else {
			let row_width = usize::from(list_area.width);
			let lines: Vec<Line<'_>> = popup
				.results
				.iter()
				.enumerate()
				.skip(popup.scroll_offset)
				.take(visible_rows)
				.map(|(idx, item)| {
					let is_selected = idx == popup.selected;
					format_popup_row(item, popup.mode, is_selected, row_width)
				})
				.collect();
			frame.render_widget(Paragraph::new(lines), list_area);
		}

		let footer_text = match popup.mode {
			PopupMode::Contents => {
				let total = if self.toc.is_empty() {
					self.text_index.pages.len()
				} else {
					self.toc.len()
				};
				format!(
					"{} / {total} items • current page {}",
					popup.results.len(),
					self.page + 1
				)
			}
			PopupMode::FullText => {
				if popup.query.trim().is_empty() {
					format!(
						"{} / {total_pages} pages indexed",
						self.text_index.indexed_count
					)
				} else {
					let capped = if popup.results.len() >= MAX_FULLTEXT_RESULTS {
						"+"
					} else {
						""
					};
					format!(
						"{}{capped} matches • {} / {total_pages} pages indexed",
						popup.results.len(),
						self.text_index.indexed_count
					)
				}
			}
		};
		frame.render_widget(
			Paragraph::new(Span::styled(footer_text, Style::new().fg(Color::Blue))),
			sections[2]
		);
	}
}

fn format_popup_row(
	item: &PopupItem,
	mode: PopupMode,
	is_selected: bool,
	row_width: usize
) -> Line<'_> {
	let base_style = if is_selected {
		Style::new().bg(Color::DarkGray).fg(Color::White)
	} else {
		Style::new()
	};
	let match_style = if is_selected {
		Style::new()
			.bg(Color::DarkGray)
			.fg(Color::Yellow)
			.add_modifier(Modifier::BOLD)
	} else {
		Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD)
	};
	let page_style = if is_selected {
		Style::new()
			.bg(Color::DarkGray)
			.fg(Color::Cyan)
			.add_modifier(Modifier::BOLD)
	} else {
		Style::new().fg(Color::Cyan)
	};

	let prefix = if is_selected { "▸ " } else { "  " };
	let page_label = format!("p. {}", item.page + 1);

	let mut spans = Vec::new();
	spans.push(Span::styled(prefix, page_style));

	match mode {
		PopupMode::Contents => {
			let indent_len = (item.depth * 2).min(12);
			let indent = " ".repeat(indent_len);
			if !indent.is_empty() {
				spans.push(Span::styled(indent, base_style));
			}

			let reserved = 2 + indent_len + page_label.len() + 2;
			let max_text_chars = row_width.saturating_sub(reserved).max(8);
			let (display_text, adjusted_matches) =
				slice_text_window(&item.text, &item.matched_indices, max_text_chars, false);
			let text_len = display_text.chars().count();
			push_highlighted_spans(
				&mut spans,
				&display_text,
				&adjusted_matches,
				base_style,
				match_style
			);

			let used = 2 + indent_len + text_len + page_label.len();
			let pad = row_width.saturating_sub(used).max(1);
			spans.push(Span::styled(" ".repeat(pad), base_style));
			spans.push(Span::styled(page_label, page_style));
		}
		PopupMode::FullText => {
			let padded_page = format!("{page_label:>6} ");
			let sep = "│ ";
			let reserved = 2 + padded_page.len() + 2;
			let max_text_chars = row_width.saturating_sub(reserved).max(8);

			spans.push(Span::styled(padded_page, page_style));
			spans.push(Span::styled(
				sep,
				if is_selected {
					Style::new().bg(Color::DarkGray).fg(Color::Gray)
				} else {
					Style::new().fg(Color::DarkGray)
				}
			));

			let (display_text, adjusted_matches) =
				slice_text_window(&item.text, &item.matched_indices, max_text_chars, true);
			let text_len = display_text.chars().count();
			push_highlighted_spans(
				&mut spans,
				&display_text,
				&adjusted_matches,
				base_style,
				match_style
			);

			let used = 2 + 7 + 2 + text_len;
			if is_selected && row_width > used {
				spans.push(Span::styled(" ".repeat(row_width - used), base_style));
			}
		}
	}

	Line::from(spans)
}

fn slice_text_window(
	text: &str,
	matched_indices: &[usize],
	max_chars: usize,
	center_on_match: bool
) -> (String, Vec<usize>) {
	let chars: Vec<char> = text.chars().collect();
	if chars.len() <= max_chars {
		return (text.to_owned(), matched_indices.to_vec());
	}

	let first_match = matched_indices.first().copied().unwrap_or(0);
	let start = if center_on_match && first_match > max_chars / 3 {
		first_match
			.saturating_sub(max_chars / 3)
			.min(chars.len().saturating_sub(max_chars))
	} else {
		0
	};

	let has_prefix_ellipsis = start > 0;
	let usable = max_chars.saturating_sub(usize::from(has_prefix_ellipsis) + 1);
	let end = (start + usable).min(chars.len());
	let has_suffix_ellipsis = end < chars.len();

	let mut out = String::with_capacity(max_chars + 4);
	let offset = usize::from(has_prefix_ellipsis);
	if has_prefix_ellipsis {
		out.push('…');
	}
	for &ch in &chars[start..end] {
		out.push(ch);
	}
	if has_suffix_ellipsis {
		out.push('…');
	}

	let adjusted = matched_indices
		.iter()
		.copied()
		.filter(|&idx| idx >= start && idx < end)
		.map(|idx| idx - start + offset)
		.collect();

	(out, adjusted)
}

fn push_highlighted_spans(
	spans: &mut Vec<Span<'_>>,
	text: &str,
	matched_indices: &[usize],
	base_style: Style,
	match_style: Style
) {
	let mut buf = String::new();
	let mut current_is_match = false;
	let mut match_cursor = 0usize;

	for (idx, ch) in text.chars().enumerate() {
		while match_cursor < matched_indices.len() && matched_indices[match_cursor] < idx {
			match_cursor += 1;
		}
		let is_match = matched_indices
			.get(match_cursor)
			.is_some_and(|&m| m == idx);

		if idx > 0 && is_match != current_is_match {
			let style = if current_is_match {
				match_style
			} else {
				base_style
			};
			spans.push(Span::styled(std::mem::take(&mut buf), style));
		}
		current_is_match = is_match;
		buf.push(ch);
	}

	if !buf.is_empty() {
		let style = if current_is_match {
			match_style
		} else {
			base_style
		};
		spans.push(Span::styled(buf, style));
	}
}

static HELP_PAGE: &str = "\
l, h, left, right:
    Go forward/backwards a single page
j, k, down, up:
    Go forwards/backwards a screen's worth of pages
q, esc:
    Quit
g:
    Go to specific page (type numbers after 'g')
cmd+e, ctrl+e, e:
    Fuzzy search contents / outline (Tab switches to whole-PDF search)
cmd+f, ctrl+f:
    Fuzzy search across whole PDF
cmd+p, ctrl+p, cmd+o, p, o:
    Switch PDF (fuzzy Recent PDFs & Reading List picker)
cmd+[, cmd+], [, ], ctrl+o:
    Go back/forward in page history
/:
    Fuzzy search & highlight in PDF
n, N:
    Next/Previous search result
i:
    Toggle transparent dark mode
f:
    Remove borders/fullscreen
m, 1/2/3/0:
    Set pages side-by-side (cycle with 'm', or 1/2/3/0 for auto)
?:
    Show this page
ctrl+z:
    Suspend & background tdf \
";

static KITTY_HELP: &str = "\
When using Kitty Protocol:
z:
    Toggle between fill-screen and fit-screen
o/O (when on fill-screen):
    Zoom in and out, respectively
gg/G (when on fill-screen):
    Scroll to top/bottom of page
H, J, K, L (when zoomed in):
    Pan direction around page
0/$ (when on fill-screen):
    Scroll to left/right side of page
r:
		Rotate by 90 degrees
";

pub enum InputAction {
	Redraw,
	JumpingToPage(usize),
	JumpAndSearch { page: usize, term: String },
	Search(String),
	RequestTextIndex,
	OpenFilePicker,
	QuitApp,
	Invert,
	Rotate,
	Fullscreen,
	SetMaxWide(Option<NonZeroUsize>),
	SwitchRenderZoom(crate::FitOrFill)
}

#[derive(Copy, Clone)]
enum PageChange {
	Prev,
	Next
}

#[derive(Copy, Clone)]
enum ChangeAmount {
	WholeScreen,
	Single
}

pub enum MessageSetting {
	Some(BottomMessage),
	Default,
	Reset,
	Pop
}

#[cfg(test)]
mod tests {
	use crossterm::event::{KeyEvent, KeyEventKind, KeyEventState};

	use super::*;

	#[test]
	fn initial_page_clamps_and_shows_resumed_notice() {
		let mut tui = Tui::new("test.pdf".into(), None, false, false, 40);
		assert_eq!(tui.page, 40, "should start at requested initial page");

		// Document shrank to 10 pages; should clamp to last valid page (index 9 -> page 10)
		tui.set_n_pages(10);
		assert_eq!(tui.page, 9, "page should clamp to n_pages - 1");
		assert!(
			matches!(tui.bottom_msg, BottomMessage::Resumed(10)),
			"should show resumed notice for clamped page"
		);

		// Turning a page should dismiss the resumed notice
		let left = Event::Key(KeyEvent {
			code: KeyCode::Char('h'),
			modifiers: KeyModifiers::NONE,
			kind: KeyEventKind::Press,
			state: KeyEventState::NONE
		});
		let action = tui.handle_event(&left);
		assert!(
			matches!(action, Some(InputAction::JumpingToPage(8))),
			"moving left should jump to page index 8"
		);
		assert!(
			matches!(tui.bottom_msg, BottomMessage::Help),
			"resumed notice should pop back to help on page turn"
		);
	}

	#[test]
	fn cmd_e_popup_fuzzy_filters_toc_and_full_pdf() {
		let mut tui = Tui::new("book.pdf".into(), None, false, false, 0);
		tui.set_n_pages(5);
		tui.set_toc(vec![
			TocEntry {
				title: "Chapter 1: Introduction".into(),
				page: 0,
				depth: 0
			},
			TocEntry {
				title: "Chapter 2: Algebraic Topology".into(),
				page: 3,
				depth: 0
			}
		]);
		tui.add_page_lines_batch(vec![
			PageText {
				page_num: 1,
				lines: vec!["Fundamental groups and covering spaces".into()]
			},
			PageText {
				page_num: 4,
				lines: vec!["Homology groups of manifolds".into()]
			}
		]);

		let key = |code, modifiers| {
			Event::Key(KeyEvent {
				code,
				modifiers,
				kind: KeyEventKind::Press,
				state: KeyEventState::NONE
			})
		};

		// Cmd+E opens fuzzy contents popup
		let opened = tui.handle_event(&key(KeyCode::Char('e'), KeyModifiers::SUPER));
		assert!(
			matches!(opened, Some(InputAction::Redraw)),
			"Cmd+E should open popup"
		);
		assert!(tui.popup.is_some(), "popup should be active");

		// Fuzzy-type "topolgy" (with typo!) to filter TOC
		for ch in "topolgy".chars() {
			tui.handle_event(&key(KeyCode::Char(ch), KeyModifiers::NONE));
		}
		assert_eq!(
			tui.popup.as_ref().map(|p| p.results.len()),
			Some(1),
			"typo query should match Algebraic Topology"
		);

		// Press Enter to jump to page 3
		let jump = tui.handle_event(&key(KeyCode::Enter, KeyModifiers::NONE));
		assert!(
			matches!(jump, Some(InputAction::JumpingToPage(3))),
			"Enter should jump to selected TOC page"
		);
		assert!(tui.popup.is_none(), "popup should close after Enter");

		// Open popup again, press Tab to switch to Full PDF mode, search "fndmntl" / "fundmental"
		tui.handle_event(&key(KeyCode::Char('e'), KeyModifiers::CONTROL));
		tui.handle_event(&key(KeyCode::Tab, KeyModifiers::NONE));
		for ch in "fundmental".chars() {
			tui.handle_event(&key(KeyCode::Char(ch), KeyModifiers::NONE));
		}
		assert_eq!(
			tui.popup.as_ref().map(|p| p.results.len()),
			Some(1),
			"whole-PDF fuzzy search should find page 1 with typo tolerance"
		);
		let jump_search = tui.handle_event(&key(KeyCode::Enter, KeyModifiers::NONE));
		assert!(
			matches!(
				jump_search,
				Some(InputAction::JumpAndSearch { page: 1, .. })
			),
			"Enter in Full PDF mode should jump to page 1 and highlight query"
		);
	}

	#[test]
	fn cmd_brackets_navigate_back_and_forward() {
		let mut tui = Tui::new("book.pdf".into(), None, false, false, 0);
		tui.set_n_pages(50);

		let key = |code, modifiers| {
			Event::Key(KeyEvent {
				code,
				modifiers,
				kind: KeyEventKind::Press,
				state: KeyEventState::NONE
			})
		};

		// Jump 0 -> 10 -> 30
		tui.set_page(10);
		tui.set_page(30);
		assert_eq!(tui.page, 30, "should be on page 30");

		// Cmd+[ goes back to 10, then 0
		assert!(
			matches!(
				tui.handle_event(&key(KeyCode::Char('['), KeyModifiers::SUPER)),
				Some(InputAction::JumpingToPage(10))
			),
			"first Cmd+[ should go back to 10"
		);
		assert!(
			matches!(
				tui.handle_event(&key(KeyCode::Char('['), KeyModifiers::SUPER)),
				Some(InputAction::JumpingToPage(0))
			),
			"second Cmd+[ should go back to 0"
		);
		assert!(
			tui.handle_event(&key(KeyCode::Char('['), KeyModifiers::SUPER))
				.is_none(),
			"no further back history should return None"
		);

		// Cmd+] goes forward to 10, then 30
		assert!(
			matches!(
				tui.handle_event(&key(KeyCode::Char(']'), KeyModifiers::SUPER)),
				Some(InputAction::JumpingToPage(10))
			),
			"first Cmd+] should go forward to 10"
		);
		assert!(
			matches!(
				tui.handle_event(&key(KeyCode::Char(']'), KeyModifiers::SUPER)),
				Some(InputAction::JumpingToPage(30))
			),
			"second Cmd+] should go forward to 30"
		);

		// Navigating to a new page after going back clears forward history
		tui.handle_event(&key(KeyCode::Char('['), KeyModifiers::NONE));
		assert_eq!(tui.page, 10, "plain [ should also go back");
		tui.set_page(25);
		assert!(
			tui.handle_event(&key(KeyCode::Char(']'), KeyModifiers::SUPER))
				.is_none(),
			"forward history should clear after branching to a new page"
		);
	}

	#[test]
	fn max_wide_can_be_changed_live() {
		let mut tui = Tui::new("book.pdf".into(), None, false, false, 0);
		let key = |c| {
			Event::Key(KeyEvent {
				code: KeyCode::Char(c),
				modifiers: KeyModifiers::NONE,
				kind: KeyEventKind::Press,
				state: KeyEventState::NONE
			})
		};

		assert_eq!(tui.page_constraints.max_wide, None, "starts in auto mode");
		tui.handle_event(&key('m'));
		assert_eq!(
			tui.page_constraints.max_wide.map(NonZeroUsize::get),
			Some(1),
			"first m switches to 1 page"
		);
		tui.handle_event(&key('m'));
		assert_eq!(
			tui.page_constraints.max_wide.map(NonZeroUsize::get),
			Some(2),
			"second m switches to 2 pages"
		);
		tui.handle_event(&key('m'));
		assert_eq!(
			tui.page_constraints.max_wide.map(NonZeroUsize::get),
			Some(3),
			"third m switches to 3 pages"
		);
		tui.handle_event(&key('m'));
		assert_eq!(
			tui.page_constraints.max_wide, None,
			"fourth m returns to auto"
		);

		tui.handle_event(&key('3'));
		assert_eq!(
			tui.page_constraints.max_wide.map(NonZeroUsize::get),
			Some(3),
			"3 sets max_wide to 3"
		);
		tui.handle_event(&key('0'));
		assert_eq!(
			tui.page_constraints.max_wide, None,
			"0 resets max_wide to auto"
		);

		assert!(
			matches!(tui.handle_event(&key('p')), Some(InputAction::OpenFilePicker)),
			"p should open recent/reading picker from inside tdf"
		);
		assert!(
			matches!(tui.handle_event(&key('o')), Some(InputAction::OpenFilePicker)),
			"o (when not zoomed) should open recent/reading picker from inside tdf"
		);
	}
}
