use std::{collections::VecDeque, num::NonZeroUsize, path::Path, thread::sleep, time::Duration};

use flume::{Receiver, SendError, Sender, TryRecvError};
use mupdf::{
	Colorspace, Document, Matrix, Outline, Page, Pixmap, Point, Quad, TextPageFlags,
	text_page::SearchHitResponse
};
use ratatui::layout::Rect;

use crate::{
	FitOrFill, PrerenderLimit, ScaledResult, fuzzy, scale_img_for_area,
	skip::InterleavedAroundWithMax
};

const KITTY_MAX_W_OR_H: f32 = 10_000.0;

#[derive(Debug)]
pub enum RenderNotif {
	Area(Rect),
	JumpToPage(usize),
	PageNeedsReRender(usize),
	Search(String),
	SwitchFitOrFill(FitOrFill),
	SetMaxWide(Option<NonZeroUsize>),
	IndexText,
	Reload,
	Invert,
	Rotate
}

#[derive(Debug)]
pub enum RenderError {
	Notify(notify::Error),
	Doc(mupdf::error::Error),
	Converting(String)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TocEntry {
	pub title: String,
	pub page: usize,
	pub depth: usize
}

#[derive(Debug, Clone)]
pub struct PageText {
	pub page_num: usize,
	pub lines: Vec<String>
}

pub enum RenderInfo {
	NumPages(usize),
	Toc(Vec<TocEntry>),
	PageLinesBatch(Vec<PageText>),
	Page(PageInfo),
	SearchResults { page_num: usize, num_results: usize },
	Reloaded
}

#[derive(Debug, Copy, Clone)]
pub enum RotateDirection {
	Deg0,
	Deg90,
	Deg180,
	Deg270
}

#[derive(Clone)]
pub struct PageInfo {
	pub img_data: ImageData,
	pub page_num: usize,
	pub result_rects: Vec<HighlightRect>,
	pub transparent_dark: bool,
	pub fg_rgb: [u8; 3]
}

#[derive(Clone)]
pub struct ImageData {
	pub pixels: Vec<u8>,
	pub cell_w: u16,
	pub cell_h: u16
}

#[derive(Default)]
struct PrevRender {
	successful: bool,
	num_search_found: Option<usize>
}

pub const MUPDF_BLACK: i32 = 0;
pub const MUPDF_WHITE: i32 = i32::from_be_bytes([0, 0xff, 0xff, 0xff]);

#[derive(Debug, Clone, Copy)]
pub struct ColorScheme {
	pub black: i32,
	pub white: i32,
	pub invert_black: i32,
	pub invert_white: i32,
	pub transparent_on_invert: bool
}

impl ColorScheme {
	#[must_use]
	pub const fn standard(black: i32, white: i32) -> Self {
		Self {
			black,
			white,
			invert_black: white,
			invert_white: black,
			transparent_on_invert: false
		}
	}
}

#[inline]
pub fn fill_default<T: Default>(vec: &mut Vec<T>, size: usize) {
	vec.clear();
	vec.resize_with(size, T::default);
}

// this function has to be sync (non-async) because the mupdf::Document needs to be held during
// most of it, but that's basically just a wrapper around `*c_void` cause it's just a binding to C
// code, so it's !Send and thus can't be held across await points. So we can't call any of the
// async `send` or `recv` methods in this function body, since those create await points. Which
// means we need to call blocking_(send|recv). Those functions panic if called in an async context.
// So here we are.
// Also we just kinda 'unwrap' all of the send/recv calls here 'cause if they return an error, that
// means the other side's disconnected, which means that the main thread has panicked, which means
// we're done.
// We're allowing passing by value here because this is only called once, at the beginning of the
// program, and the arguments that 'should' be passed by value (`receiver` and `size`) would
// probably be more performant if accessed by-value instead of through a reference. Probably.
#[expect(clippy::needless_pass_by_value, clippy::too_many_arguments)]
pub fn start_rendering(
	path: &Path,
	sender: Sender<Result<RenderInfo, RenderError>>,
	receiver: Receiver<RenderNotif>,
	col_h: u16,
	col_w: u16,
	prerender: PrerenderLimit,
	colors: ColorScheme,
	initial_page: usize,
	initial_invert: bool,
	initial_max_wide: Option<NonZeroUsize>
) -> Result<(), SendError<Result<RenderInfo, RenderError>>> {
	// We want this outside of 'reload so that if the doc reloads, the search term that somebody
	// set will still get highlighted in the reloaded doc
	let mut search_term = None;

	// And although the font size could theoretically change, we aren't accounting for that right
	// now, so we just use the values passed in.

	let mut stored_doc = None;
	let mut invert = initial_invert;
	let mut rotate = RotateDirection::Deg0;
	let mut preserved_area = None;
	let mut fit_or_fill = FitOrFill::Fit;
	let mut max_wide = initial_max_wide;
	let mut start_point = initial_page;
	let mut index_text_requested = false;

	let mut need_rerender = VecDeque::new();

	#[cfg(windows)]
	let path = path.to_string_lossy();

	'reload: loop {
		// Need to do this weird borrow thing so that we convert `Cow<'_, str>` -> `&str` on windows
		// and keep unix a `&Path` -> `&Path` 'cause there are different requirements within mupdf
		// about file paths per-platform
		#[cfg_attr(unix, expect(clippy::borrow_deref_ref))]
		let doc = match Document::open(&*path) {
			Err(e) => {
				// if there's an error, tell the main loop
				sender.send(Err(RenderError::Doc(e)))?;

				match stored_doc {
					Some(ref d) => d,
					None => {
						// then wait for a reload notif (since what probably happened is that the file was
						// temporarily removed to facilitate a save or something like that)
						while let Ok(msg) = receiver.recv() {
							// and once that comes, just try to reload again
							if matches!(msg, RenderNotif::Reload) {
								continue 'reload;
							}
						}
						// if that while let Ok ever fails and we exit out of that loop, the main thread is
						// done, so we're fine to just return
						return Ok(());
					}
				}
			}
			Ok(d) => {
				if stored_doc.is_some() {
					sender.send(Ok(RenderInfo::Reloaded))?;
				}
				&*stored_doc.insert(d)
			}
		};

		let n_pages = match doc.page_count() {
			Ok(n) => match NonZeroUsize::new(n as usize) {
				Some(n) => n,
				None => {
					sleep(Duration::from_secs(1));
					continue 'reload;
				}
			},
			Err(e) => {
				sender.send(Err(RenderError::Doc(e)))?;
				// just basic backoff i think
				sleep(Duration::from_secs(1));
				continue 'reload;
			}
		};

		sender.send(Ok(RenderInfo::NumPages(n_pages.get())))?;

		let toc = doc
			.outlines()
			.map(|outlines| flatten_outlines(&outlines, n_pages.get()))
			.unwrap_or_default();
		sender.send(Ok(RenderInfo::Toc(toc)))?;

		// We're using this vec to indicate which page numbers have already been rendered, to
		// support people jumping to specific pages and having quick rendering results. We
		// `split_at_mut` at 0 initially (which bascially makes `right == rendered && left == []`),
		// doing basically nothing, but if we get a notification that something has been jumped to,
		// then we can split at that page and render at both sides of it
		let mut rendered = Vec::new();
		fill_default::<PrevRender>(&mut rendered, n_pages.get());
		let mut text_indexed = vec![false; n_pages.get()];
		let mut next_index_page = 0usize;
		start_point = start_point.min(n_pages.get() - 1);

		// This is kinda a weird way of doing this, but if we get a notification that the area
		// changed, we want to start re-rending all of the pages, but we don't want to reload the
		// document. If there was a mechanism to say 'start this for-loop over' then I would do
		// that, but I don't think such a thing exists, so this is our attempt
		'render_pages: loop {
			// next, we gotta wait 'til we get told what the current starting area is so that we can
			// set it to know what to render to
			let area = preserved_area.unwrap_or_else(|| {
				let new_area = loop {
					match receiver.recv().unwrap() {
						RenderNotif::Area(r) => break r,
						RenderNotif::JumpToPage(page) => {
							start_point = page.min(n_pages.get() - 1);
						}
						RenderNotif::IndexText => {
							index_text_requested = true;
						}
						_ => ()
					}
				};
				preserved_area = Some(new_area);
				new_area
			});

			let area_w = f32::from(area.width) * f32::from(col_w);
			let area_h = f32::from(area.height) * f32::from(col_h);
			let page_area_w = match max_wide {
				Some(n) => area_w / (n.get() as f32),
				None => area_w
			};

			// what we do with a notif is the same regardless of if we're in the middle of
			// rendering the list of pages or we're all done
			macro_rules! handle_notif {
				($notif:ident) => {{
					match $notif {
						RenderNotif::Reload => continue 'reload,
						RenderNotif::Invert => {
							invert = !invert;
							for page in &mut rendered {
								page.successful = false;
							}
							continue 'render_pages;
						}
						RenderNotif::Area(new_area) => {
							preserved_area = Some(new_area);
							fill_default(&mut rendered, n_pages.get());
							continue 'render_pages;
						}
						RenderNotif::SwitchFitOrFill(f_or_f) =>
							if f_or_f != fit_or_fill {
								fit_or_fill = f_or_f;
								fill_default(&mut rendered, n_pages.get());
								continue 'render_pages;
							},
						RenderNotif::SetMaxWide(new_max) =>
							if new_max != max_wide {
								max_wide = new_max;
								for page in &mut rendered {
									page.successful = false;
								}
								continue 'render_pages;
							},
						RenderNotif::JumpToPage(page) => {
							start_point = page.min(n_pages.get() - 1);
							continue 'render_pages;
						}
						RenderNotif::IndexText => {
							index_text_requested = true;
							continue 'render_pages;
						}
						RenderNotif::PageNeedsReRender(page) => {
							rendered[page].successful = false;
							need_rerender.push_back(page);
							continue 'render_pages;
						}
						RenderNotif::Search(term) => {
							if term.is_empty() {
								// If the term is set to nothing, then we don't need to re-render
								// the pages wherein there were already no search results. So this
								// is a little optimization to allow that.
								for page in &mut rendered {
									if page.num_search_found.is_some_and(|n| n > 0) {
										page.num_search_found = Some(0);
										page.successful = false;
									}
								}
								search_term = None;
							} else {
								// But if the term is set to something new, we need to reset all of
								// the 'contained_term' fields so that if they now contain the
								// term, we can render them with the term, but if they don't, we
								// don't need to re-render and send it over again.
								for page in &mut rendered {
									page.num_search_found = None;
								}
								search_term = Some(term);
							}
							continue 'render_pages;
						}
						RenderNotif::Rotate => {
							rotate = match rotate {
								RotateDirection::Deg0 => RotateDirection::Deg90,
								RotateDirection::Deg90 => RotateDirection::Deg180,
								RotateDirection::Deg180 => RotateDirection::Deg270,
								RotateDirection::Deg270 => RotateDirection::Deg0
							};
							for page in &mut rendered {
								page.successful = false;
							}
							continue 'render_pages;
						}
					}
				}};
			}

			let any_not_searched = rendered.iter().any(|r| r.num_search_found.is_none());
			let any_not_indexed = index_text_requested && next_index_page < n_pages.get();

			// If the user opened the fuzzy search popup and we haven't finished indexing the
			// document's text yet, index fast batches of pages right away (checking for new
			// notifications between batches so jumping or resizing stays instant).
			if any_not_indexed {
				const INDEX_BATCH: usize = 20;
				while next_index_page < n_pages.get() {
					let end = (next_index_page + INDEX_BATCH).min(n_pages.get());
					let mut batch = Vec::with_capacity(end - next_index_page);
					for (page_num, indexed) in text_indexed
						.iter_mut()
						.enumerate()
						.take(end)
						.skip(next_index_page)
					{
						if *indexed {
							continue;
						}
						let lines = doc
							.load_page(page_num as i32)
							.and_then(|page| extract_page_lines(&page))
							.unwrap_or_default();
						*indexed = true;
						batch.push(PageText { page_num, lines });
					}
					next_index_page = end;

					if !batch.is_empty() {
						sender.send(Ok(RenderInfo::PageLinesBatch(batch)))?;
					}

					match receiver.try_recv() {
						Err(TryRecvError::Empty) => (),
						Err(TryRecvError::Disconnected) => return Ok(()),
						Ok(msg) => handle_notif!(msg)
					}
				}
			}

			// This is our iterator over all the pages we want to look at and render. It uses this
			// weird 'interleave' thing to render pages on *both sides* of the currently-displayed
			// page in case they device to go forward or backwards.
			let page_iter = PopOnNext {
				inner: &mut need_rerender
			}
			.chain(InterleavedAroundWithMax::new(start_point, 0, n_pages).take(
				match (&prerender, &search_term) {
					// If the user has limited the amount of pages they want to prerender, then we
					// just do what they ask. Nice and easy.
					(PrerenderLimit::Limited(l), _) => l.get(),
					// If they haven't limited it, but we don't have any search term that we're
					// currently looking for, just go for all of it
					(PrerenderLimit::All, None) => n_pages.get(),
					// If they haven't limited it, and we DO have a search term we need to look
					// for, just do 20 so that we don't dramatically slow down the search process
					// since they've specifically initiated that and so we want it to take priority
					(PrerenderLimit::All, Some(_)) =>
						if any_not_searched {
							20
						} else {
							n_pages.get()
						},
				}
			));

			// we go through each page
			for page_num in page_iter {
				let rendered = &mut rendered[page_num];

				// we only want to continue if one of the following is met:
				// 1. It failed to render last time (we want to retry)
				// 2. The `contained_term` is set to Unknown, meaning that we need to at least
				//    check if it contains the current term to see if it needs a re-render
				if rendered.successful && rendered.num_search_found.is_some() {
					continue;
				}

				// We know this is in range 'cause we're iterating over it but we still just want
				// to be safe
				let page = match doc.load_page(page_num as i32) {
					Err(e) => {
						sender.send(Err(RenderError::Doc(e)))?;
						continue;
					}
					Ok(p) => p
				};

				// render the page
				match render_single_page_to_ctx(
					&page,
					search_term.as_deref(),
					rendered,
					invert,
					colors,
					fit_or_fill,
					rotate,
					(page_area_w, area_h)
				) {
					// If that fn returned Some, that means it needed to be re-rendered for some
					// reason or another, so we're sending it here
					Ok(ctx) => {
						let w = ctx.pixmap.width();
						let h = ctx.pixmap.height();
						let cap = (w * h * u32::from(ctx.pixmap.n())) as usize + 16;
						let mut pixels = Vec::with_capacity(cap);
						if let Err(e) = ctx.pixmap.write_to(&mut pixels, mupdf::ImageFormat::PNM) {
							sender.send(Err(RenderError::Doc(e)))?;
							continue;
						}

						log::debug!("got pixmap for page {page_num} with WxH {w}x{h}");

						rendered.num_search_found = Some(ctx.result_rects.len());
						rendered.successful = true;

						let transparent_dark = invert && colors.transparent_on_invert;
						let fg_bytes = colors.invert_black.to_be_bytes();
						let fg_rgb = [fg_bytes[1], fg_bytes[2], fg_bytes[3]];

						sender.send(Ok(RenderInfo::Page(PageInfo {
							img_data: ImageData {
								pixels,
								cell_w: (ctx.surface_w / f32::from(col_w)) as u16,
								cell_h: (ctx.surface_h / f32::from(col_h)) as u16
							},
							page_num,
							result_rects: ctx.result_rects,
							transparent_dark,
							fg_rgb
						})))?;
					}
					// And if we got an error, then obviously we need to propagate that
					Err(e) => sender.send(Err(RenderError::Doc(e)))?
				}

				// check if we've been told to change the area that we're rendering to,
				// or if we're told to rerender
				match receiver.try_recv() {
					// If it's disconnected, then the main loop is done, so we should just give up
					Err(TryRecvError::Disconnected) => return Ok(()),
					Ok(notif) => handle_notif!(notif),
					Err(TryRecvError::Empty) => ()
				}
			}

			// Now, if we have a search term, we want to look through the rest of the document past
			// what we've just rendered (and looked at the search results of)
			if let Some(ref term) = search_term {
				let mut search_start = start_point;
				loop {
					// hmm maybe this would be nice to make configurable but whatever
					const SEARCH_AT_TIME: usize = 20;

					// So now we want to look through all the remaining pages, starting after this
					// current one (we don't do interleaving here 'cause I'm lazy
					let page_idx = rendered[search_start..]
						.iter_mut()
						.enumerate()
						// And we only want to take max SEARCH_AT_TIME of them since we don't want
						// to block on this for *too* long
						.take(SEARCH_AT_TIME)
						// And we only want the ones that we still don't know about...
						.filter(|(_, r)| r.num_search_found.is_none())
						// And then adjust the index to be correct for the actual page number
						.map(|(idx, r)| (idx + search_start, r));

					// then we go through each...
					for (page_num, rendered) in page_idx {
						// We get the number of results (using the function that specifically just
						// counts them instead of determining the quads of them all)
						let num_results = doc
							.load_page(page_num as i32)
							.and_then(|page| count_search_results(&page, term))
							.unwrap();

						// And mark that whatever else was rendered last is not relevant anymore if
						// there are results that need to be rendered
						if num_results > 0 {
							rendered.successful = false;
						}
						// Mark the `contained_term` field with this updated value...
						rendered.num_search_found = Some(num_results);

						// And send it over to the tui so that they can know and use it to
						// determine what next page to jump to
						sender.send(Ok(RenderInfo::SearchResults {
							page_num,
							num_results
						}))?;
					}

					// then once we're done with this iteration, we increment search_start to
					// prepare for the next iteration
					search_start += SEARCH_AT_TIME;

					// now, we want to check if we've gone past the end - if so, we go back to the
					// beginning so we can get the pages before the current one.
					if search_start > n_pages.get() {
						if start_point == 0 {
							break;
						}

						search_start = 0;
					} else if ((search_start - SEARCH_AT_TIME) + 1..search_start)
						.contains(&start_point)
					{
						// And if we are back at the place we started, we've looked through all the
						// pages. Quit.
						break;
					}

					match receiver.try_recv() {
						// If there are no messages left for us, just continue in this loop
						Err(TryRecvError::Empty) => (),
						Err(TryRecvError::Disconnected) => return Ok(()),
						Ok(msg) => handle_notif!(msg)
					}
				}
			}

			// So now we've just *searched* all the pages but not necessarily rendered all of them.
			// So if there are any we have yet to render, we need to loop back to the beginning of
			// this loop to continue rendering all of them
			if rendered.iter().any(|r| !r.successful) && prerender == PrerenderLimit::All {
				continue;
			}

			// Then once we've rendered all these pages, wait until we get another notification
			// that this doc needs to be reloaded
			// This once returned None despite the main thing being still connected (I think, at
			// least), so I'm just being safe here
			let Ok(msg) = receiver.recv() else {
				return Ok(());
			};

			handle_notif!(msg);
		}
	}
}

struct RenderedContext {
	pixmap: Pixmap,
	surface_w: f32,
	surface_h: f32,
	result_rects: Vec<HighlightRect>
}

#[expect(clippy::too_many_arguments)]
fn render_single_page_to_ctx(
	page: &Page,
	search_term: Option<&str>,
	prev_render: &PrevRender,
	invert: bool,
	colors: ColorScheme,
	fit_or_fill: FitOrFill,
	rotate: RotateDirection,
	(area_w, area_h): (f32, f32)
) -> Result<RenderedContext, mupdf::error::Error> {
	let result_rects = match prev_render.num_search_found {
		None => search_page(page, search_term, 0)?,
		Some(0) => Vec::new(),
		Some(count @ 1..) => search_page(page, search_term, count)?
	};

	// then, get the size of the page
	let bounds = page.bounds()?;
	let page_dim = match rotate {
		RotateDirection::Deg0 | RotateDirection::Deg180 =>
			(bounds.x1 - bounds.x0, bounds.y1 - bounds.y0),
		RotateDirection::Deg90 | RotateDirection::Deg270 =>
			(bounds.y1 - bounds.y0, bounds.x1 - bounds.x0),
	};

	let scaled = scale_img_for_area(page_dim, (area_w, area_h), fit_or_fill);
	let ScaledResult {
		width: mut surface_w,
		height: mut surface_h,
		mut scale_factor
	} = scaled;

	if surface_w > KITTY_MAX_W_OR_H || surface_h > KITTY_MAX_W_OR_H {
		let descale = (surface_w / KITTY_MAX_W_OR_H).max(surface_h / KITTY_MAX_W_OR_H);
		surface_w /= descale;
		surface_h /= descale;
		scale_factor /= descale;
	}

	let colorspace = Colorspace::device_rgb();
	let mut matrix = Matrix::new_scale(scale_factor, scale_factor);
	match rotate {
		RotateDirection::Deg0 => matrix.rotate(0.0),
		RotateDirection::Deg90 => matrix.rotate(90.0),
		RotateDirection::Deg180 => matrix.rotate(180.0),
		RotateDirection::Deg270 => matrix.rotate(270.0)
	};

	let mut pixmap = page.to_pixmap(&matrix, &colorspace, false, false)?;
	if invert {
		// In transparent dark mode, converter transforms the raw light-paper RGB into
		// hue-preserving RGBA32 with alpha=0 for paper background.
		if !colors.transparent_on_invert {
			pixmap.tint(colors.invert_black, colors.invert_white)?;
		}
	} else if colors.black != MUPDF_BLACK || colors.white != MUPDF_WHITE {
		pixmap.tint(colors.black, colors.white)?;
	}

	let (x_res, y_res) = pixmap.resolution();
	let new_x = (x_res as f32 * scale_factor) as i32;
	let new_y = (y_res as f32 * scale_factor) as i32;

	pixmap.set_resolution(new_x, new_y);

	let result_rects = result_rects
		.into_iter()
		.map(|quad| {
			let ul_x = (quad.ul.x * scale_factor) as u32;
			let ul_y = (quad.ul.y * scale_factor) as u32;
			let lr_x = (quad.lr.x * scale_factor) as u32;
			let lr_y = (quad.lr.y * scale_factor) as u32;
			HighlightRect {
				ul_x,
				ul_y,
				lr_x,
				lr_y
			}
		})
		.collect::<Vec<_>>();

	Ok(RenderedContext {
		pixmap,
		surface_w,
		surface_h,
		result_rects
	})
}

#[derive(Clone, Debug)]
pub struct HighlightRect {
	pub ul_x: u32,
	pub ul_y: u32,
	pub lr_x: u32,
	pub lr_y: u32
}

#[inline]
fn search_page(
	page: &Page,
	search_term: Option<&str>,
	trusted_search_results: usize
) -> Result<Vec<Quad>, mupdf::error::Error> {
	let Some(term) = search_term.map(str::trim).filter(|t| !t.is_empty()) else {
		return Ok(Vec::new());
	};

	let text_page = page.to_text_page(TextPageFlags::empty())?;
	let mut quads = Vec::with_capacity(trusted_search_results);

	for block in text_page.blocks() {
		for line in block.lines() {
			let mut line_str = String::new();
			let mut char_quads = Vec::new();
			for ch in line.chars() {
				if let Some(c) = ch.char() {
					line_str.push(c);
					char_quads.push(ch.quad());
				}
			}

			for (start, end) in fuzzy::fuzzy_match_spans(term, &line_str) {
				if let Some(merged) = merge_char_quads(&char_quads[start..end]) {
					quads.push(merged);
				}
			}
		}
	}

	// Also include MuPDF exact matches for multi-word queries that may wrap across line breaks.
	if term.contains(char::is_whitespace) {
		let _ = text_page.search_cb(term, &mut quads, |v, results| {
			for q in results {
				if !v.iter().any(|existing| quads_overlap(existing, q)) {
					v.push(q.clone());
				}
			}
			SearchHitResponse::ContinueSearch
		});
	}

	Ok(quads)
}

#[inline]
fn count_search_results(page: &Page, search_term: &str) -> Result<usize, mupdf::error::Error> {
	let term = search_term.trim();
	if term.is_empty() {
		return Ok(0);
	}

	let text_page = page.to_text_page(TextPageFlags::empty())?;
	let mut count = 0usize;

	for block in text_page.blocks() {
		for line in block.lines() {
			let mut line_str = String::new();
			for ch in line.chars() {
				if let Some(c) = ch.char() {
					line_str.push(c);
				}
			}
			count += fuzzy::fuzzy_match_spans(term, &line_str).len();
		}
	}

	if count == 0 && term.contains(char::is_whitespace) {
		text_page.search_cb(term, &mut count, |c, results| {
			*c += results.len();
			SearchHitResponse::ContinueSearch
		})?;
	}

	Ok(count)
}

fn merge_char_quads(quads: &[Quad]) -> Option<Quad> {
	let first = quads.first()?;
	let mut min_x = first.ul.x.min(first.ll.x);
	let mut min_y = first.ul.y.min(first.ur.y);
	let mut max_x = first.ur.x.max(first.lr.x);
	let mut max_y = first.ll.y.max(first.lr.y);

	for q in &quads[1..] {
		min_x = min_x.min(q.ul.x).min(q.ll.x);
		min_y = min_y.min(q.ul.y).min(q.ur.y);
		max_x = max_x.max(q.ur.x).max(q.lr.x);
		max_y = max_y.max(q.ll.y).max(q.lr.y);
	}

	Some(Quad {
		ul: Point { x: min_x, y: min_y },
		ur: Point { x: max_x, y: min_y },
		ll: Point { x: min_x, y: max_y },
		lr: Point { x: max_x, y: max_y }
	})
}

fn quads_overlap(a: &Quad, b: &Quad) -> bool {
	a.ul.x < b.lr.x && a.lr.x > b.ul.x && a.ul.y < b.lr.y && a.lr.y > b.ul.y
}

pub fn extract_page_lines(page: &Page) -> Result<Vec<String>, mupdf::error::Error> {
	let text_page = page.to_text_page(TextPageFlags::empty())?;
	let mut lines = Vec::new();

	for block in text_page.blocks() {
		for line in block.lines() {
			let mut text = String::new();
			for ch in line.chars() {
				if let Some(c) = ch.char() {
					text.push(c);
				}
			}
			let cleaned = clean_inline_text(&text);
			if !cleaned.is_empty() {
				lines.push(cleaned);
			}
		}
	}

	Ok(lines)
}

fn clean_inline_text(raw: &str) -> String {
	let mut out = String::with_capacity(raw.len());
	let mut prev_space = true;
	for ch in raw.chars() {
		if ch.is_whitespace() || ch.is_control() {
			if !prev_space {
				out.push(' ');
				prev_space = true;
			}
		} else {
			out.push(ch);
			prev_space = false;
		}
	}
	if out.ends_with(' ') {
		out.pop();
	}
	out
}

#[must_use]
pub fn flatten_outlines(outlines: &[Outline], n_pages: usize) -> Vec<TocEntry> {
	fn first_descendant_page(outline: &Outline) -> Option<usize> {
		if let Some(dest) = outline.dest {
			return Some(dest.loc.page_number as usize);
		}
		outline.down.iter().find_map(first_descendant_page)
	}

	fn walk(outlines: &[Outline], depth: usize, max_page: usize, out: &mut Vec<TocEntry>) {
		for item in outlines {
			let title = clean_inline_text(&item.title);
			if !title.is_empty()
				&& let Some(page) = first_descendant_page(item)
			{
				out.push(TocEntry {
					title,
					page: page.min(max_page),
					depth
				});
			}
			if !item.down.is_empty() {
				walk(&item.down, depth + 1, max_page, out);
			}
		}
	}

	let mut entries = Vec::new();
	walk(outlines, 0, n_pages.saturating_sub(1), &mut entries);
	entries
}

struct PopOnNext<'a> {
	inner: &'a mut VecDeque<usize>
}

impl Iterator for PopOnNext<'_> {
	type Item = usize;
	fn next(&mut self) -> Option<Self::Item> {
		self.inner.pop_front()
	}

	fn size_hint(&self) -> (usize, Option<usize>) {
		let l = self.len();
		(l, Some(l))
	}
}

impl ExactSizeIterator for PopOnNext<'_> {
	fn len(&self) -> usize {
		self.inner.len()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn real_pdf_toc_and_fuzzy_search_work() {
		let pdf_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("benches/geotopo.pdf");
		let doc = Document::open(pdf_path.to_str().expect("utf8 path"))
			.expect("should open sample geotopo.pdf");
		let n_pages = doc.page_count().expect("should read page count") as usize;
		assert!(n_pages > 10, "geotopo.pdf should have multiple pages");

		let outlines = doc.outlines().expect("should read outlines");
		let toc = flatten_outlines(&outlines, n_pages);
		for entry in &toc {
			assert!(
				entry.page < n_pages,
				"TOC entry page should be within document bounds"
			);
		}

		// Extract lines from page 0 and verify fuzzy search finds a real word even with a typo.
		let page0 = doc.load_page(0).expect("should load page 0");
		let lines = extract_page_lines(&page0).expect("should extract lines from page 0");
		assert!(!lines.is_empty(), "page 0 should contain extracted text lines");

		let sample_word = lines
			.iter()
			.flat_map(|line| line.split_whitespace())
			.map(|w| w.trim_matches(|c: char| !c.is_alphabetic()))
			.find(|w| w.len() >= 6)
			.expect("page 0 should have at least one word >= 6 chars");

		// Introduce a 1-character deletion typo in the middle of the word.
		let chars: Vec<char> = sample_word.chars().collect();
		let typo_query: String = chars
			.iter()
			.enumerate()
			.filter(|(idx, _)| *idx != 2)
			.map(|(_, ch)| *ch)
			.collect();

		let quads = search_page(&page0, Some(&typo_query), 0).expect("fuzzy search should succeed");
		assert!(
			!quads.is_empty(),
			"fuzzy search for typo '{typo_query}' should find '{sample_word}' on page 0"
		);
		let count = count_search_results(&page0, &typo_query).expect("fuzzy count should succeed");
		assert!(count >= 1, "fuzzy count should match found quads");
	}
}
