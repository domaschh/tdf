use core::{
	error::Error,
	num::{NonZeroU32, NonZeroUsize}
};
use std::{
	borrow::Cow,
	env,
	ffi::OsString,
	fs,
	io::{BufReader, IsTerminal as _, Read as _, Stdout, Write as _, stdout},
	mem,
	path::{Path, PathBuf},
	sync::{
		Arc, Mutex, RwLock,
		atomic::{AtomicBool, Ordering}
	},
	time::Duration
};

use crossterm::{
	event::{
		EventStream, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
		PushKeyboardEnhancementFlags
	},
	execute,
	terminal::{
		EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode,
		enable_raw_mode, supports_keyboard_enhancement, window_size
	}
};
use debounce::EventDebouncer;
use flexi_logger::FileSpec;
use flume::{Sender, r#async::RecvStream};
use futures_util::{FutureExt as _, stream::StreamExt as _};
use kittage::{
	action::Action,
	delete::{ClearOrDelete, DeleteConfig, WhichToDelete},
	error::{TerminalError, TransmitError}
};
use notify::{Event, EventKind, RecursiveMode, Watcher as _};
use ratatui::{Terminal, backend::CrosstermBackend};
use ratatui_image::{
	FontSize,
	picker::{Picker, ProtocolType}
};
use tdf::{
	PrerenderLimit,
	converter::{ConvertedPage, ConverterMsg, run_conversion_loop},
	ipc::{self, LiveViewerState, RemoteCommand},
	json::JsonValue,
	keyboard_enhancement_enabled,
	kitty::{
		DisplayErr, DisplayErrSource, KittyDisplay, display_kitty_images, do_shms_work, run_action
	},
	mcp, pdf_query,
	reading_list,
	recent_picker::{self, PickerTab},
	renderer::{
		self, ColorScheme, MUPDF_BLACK, MUPDF_WHITE, RenderError, RenderInfo, RenderNotif
	},
	set_keyboard_enhancement_enabled,
	state::StateStore,
	tui::{BottomMessage, InputAction, MessageSetting, Tui}
};

static TERM_INITIALIZED: AtomicBool = AtomicBool::new(false);

// Dummy struct for easy errors in main
struct WrappedErr(Cow<'static, str>);

impl std::fmt::Display for WrappedErr {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{}", self.0)
	}
}

impl std::fmt::Debug for WrappedErr {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		std::fmt::Display::fmt(self, f)
	}
}

impl std::error::Error for WrappedErr {}

fn reset_term() {
	if !TERM_INITIALIZED.swap(false, Ordering::SeqCst) {
		return;
	}
	if keyboard_enhancement_enabled() {
		_ = execute!(std::io::stdout(), PopKeyboardEnhancementFlags);
		set_keyboard_enhancement_enabled(false);
	}
	_ = disable_raw_mode();
	_ = execute!(
		std::io::stdout(),
		LeaveAlternateScreen,
		crossterm::cursor::Show,
		crossterm::event::DisableMouseCapture
	);
}

fn main() -> Result<(), WrappedErr> {
	let rt = tokio::runtime::Builder::new_multi_thread()
		.worker_threads(3)
		.enable_time()
		.build()
		.unwrap();

	rt.block_on(async move {
		let result = inner_main().await;
		reset_term();
		result
	})
}

async fn inner_main() -> Result<(), WrappedErr> {
	let hook = std::panic::take_hook();
	std::panic::set_hook(Box::new(move |info| {
		reset_term();
		hook(info);
	}));

	#[cfg(feature = "tracing")]
	console_subscriber::init();

	const DEFAULT_DEBOUNCE_DELAY: Duration = Duration::from_millis(50);

	let flags = xflags::parse_or_exit! {
		/// Display the pdf with the pages starting at the right hand size and moving left and
		/// adjust input keys to match
		optional -r,--r-to-l
		/// The maximum number of pages to display together, horizontally, at a time
		optional -m,--max-wide max_wide: NonZeroUsize
		/// Fullscreen the pdf (hide document name, page count, etc)
		optional -f,--fullscreen
		/// The time to wait for the file to stop changing before reloading, in milliseconds.
		/// Defaults to 50ms.
		optional --reload-delay reload_delay: u64
		/// The number of pages to prerender surrounding the currently-shown page; 0 means no
		/// limit. By default, there is no limit.
		optional -p,--prerender prerender: usize
		/// Custom white color, specified in css format (e.g. "FFFFFF" or "rgb(255, 255, 255)")
		optional -w,--white-color white: String
		/// Custom black color, specified in css format (e.g "000000" or "rgb(0, 0, 0)")
		optional -b,--black-color black: String
		/// Use terminal foreground/background colors for the PDF
		optional -t,--terminal-colors
		/// Start in transparent dark mode (transparent background with light text; toggle with 'i')
		optional -i,--invert
		/// Open the most recently viewed PDF where you left off
		optional -l,--last
		/// Start at page 1 instead of resuming where you left off
		optional --no-resume
		/// Open the fuzzy picker directly on the Reading List tab
		optional -B,--blogs
		/// Path to a Markdown reading list file (defaults to $TDF_READING_LIST or ~/.config/tdf/reading_list.md)
		optional --reading-list reading_list: PathBuf
		/// Run as an MCP (Model Context Protocol) stdio server for AI agents
		optional --mcp
		/// Query or control a running tdf instance:
		/// status, list, text, toc, search, image, goto, highlight
		optional --ctl ctl: String
		/// Target a specific running tdf instance by PID (used with --ctl)
		optional --pid pid: u32
		/// Print the version and exit
		optional --version
		/// PDF file to read (or argument for --ctl)
		optional file: PathBuf
	};

	if flags.version {
		println!("{}", env!("CARGO_PKG_VERSION"));
		return Ok(());
	}

	if flags.mcp {
		return mcp::run_stdio_server()
			.map_err(|e| WrappedErr(format!("MCP stdio server error: {e}").into()));
	}

	if let Some(ctl_action) = flags.ctl.as_deref() {
		return run_ctl_command(
			ctl_action,
			flags.pid,
			flags.file.as_deref(),
			flags.reading_list.as_deref()
		);
	}

	if flags.last && flags.file.is_some() {
		return Err(WrappedErr(
			"--last cannot be combined with a file argument".into()
		));
	}

	let state_store = StateStore::default_location();
	let reading_list_path =
		reading_list::resolve_reading_list_path(flags.reading_list.as_deref());

	let file = if flags.last {
		state_store
			.as_ref()
			.and_then(StateStore::last_opened)
			.map(|(saved_path, _)| saved_path)
			.ok_or_else(|| {
				WrappedErr("No previously opened PDF found to resume with --last".into())
			})?
	} else if let Some(file) = flags.file {
		if let Some(url) = file.to_str().filter(|s| reading_list::is_http_url(s)) {
			eprintln!("Fetching and preparing PDF for {url}...");
			reading_list::fetch_or_render_pdf(url, url, false)
				.map_err(|e| WrappedErr(format!("Failed to open URL {url}: {e}").into()))?
		} else {
			file
		}
	} else {
		let recent = state_store
			.as_ref()
			.map(StateStore::recent_entries)
			.unwrap_or_default();
		if recent.is_empty() && reading_list_path.is_none() {
			return Err(WrappedErr(
				"No recent PDFs or reading list found. Open a file with `tdf ./my_example_pdf.pdf` first.".into()
			));
		}
		if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
			return Err(WrappedErr(
				"Please specify the file to open, e.g. `tdf ./my_example_pdf.pdf`, or pass `--last` to reopen the last viewed file".into()
			));
		}
		let initial_tab = if flags.blogs {
			PickerTab::ReadingList
		} else {
			PickerTab::Recent
		};
		match recent_picker::pick_recent_file(&recent, reading_list_path.as_deref(), initial_tab)
			.map_err(|e| WrappedErr(format!("Couldn't open PDF / reading list picker: {e}").into()))?
		{
			Some(chosen) => chosen,
			None => return Ok(())
		}
	};

	let mut path = file
		.canonicalize()
		.map_err(|e| WrappedErr(format!("Cannot canonicalize provided file: {e}").into()))?;

	if flags.terminal_colors && (flags.black_color.is_some() || flags.white_color.is_some()) {
		return Err(WrappedErr(
			"--terminal-colors cannot be combined with --black-color or --white-color".into()
		));
	}

	let colors = if flags.terminal_colors {
		let (term_fg, term_bg) = query_terminal_colors(true);
		ColorScheme::standard(
			term_fg.unwrap_or(MUPDF_BLACK),
			term_bg.unwrap_or(MUPDF_WHITE)
		)
	} else {
		let black = flags
			.black_color
			.as_deref()
			.map(|color| {
				parse_color_to_i32(color).map_err(|e| {
					WrappedErr(
						format!(
							"Couldn't parse black color {color:?}: {e} - is it formatted like a CSS color?"
						)
						.into()
					)
				})
			})
			.transpose()?
			.unwrap_or(MUPDF_BLACK);

		let white = flags
			.white_color
			.as_deref()
			.map(|color| {
				parse_color_to_i32(color).map_err(|e| {
					WrappedErr(
						format!(
							"Couldn't parse white color {color:?}: {e} - is it formatted like a CSS color?"
						)
						.into()
					)
				})
			})
			.transpose()?
			.unwrap_or(MUPDF_WHITE);

		// When toggling dark/invert mode (`i`), default to true transparent background (RGBA32)
		// with crisp light text (using `--white-color` if provided, otherwise clean off-white).
		// If `--black-color` was explicitly specified, honor opaque tinting with that color.
		let transparent_on_invert = flags.black_color.is_none();
		let invert_fg = if flags.white_color.is_some() {
			white
		} else {
			let (term_fg, _) = query_terminal_colors(true);
			term_fg
				.filter(|&c| is_bright_color(c))
				.unwrap_or(i32::from_be_bytes([0, 0xee, 0xf0, 0xf5]))
		};

		ColorScheme {
			black,
			white,
			invert_black: invert_fg,
			invert_white: black,
			transparent_on_invert
		}
	};

	// need to keep it around throughout the lifetime of the program, but don't rly need to use it.
	// Just need to make sure it doesn't get dropped yet.
	let maybe_logger = if std::env::var("RUST_LOG").is_ok() {
		Some(
			flexi_logger::Logger::try_with_env()
				.map_err(|e| WrappedErr(format!("Couldn't create initial logger: {e}").into()))?
				.log_to_file(FileSpec::try_from("./debug.log").map_err(|e| {
					WrappedErr(format!("Couldn't create FileSpec for logger: {e}").into())
				})?)
				.start()
				.map_err(|e| WrappedErr(format!("Can't start logger: {e}").into()))?
		)
	} else {
		None
	};

	let mut window_size = window_size().map_err(|e| {
		WrappedErr(format!("Can't get your current terminal window size: {e}").into())
	})?;

	if window_size.width == 0 || window_size.height == 0 {
		let (w, h) = get_font_size_through_stdio()?;

		window_size.width = w;
		window_size.height = h;
	}

	let cell_height_px = window_size.height / window_size.rows;
	let cell_width_px = window_size.width / window_size.columns;

	execute!(
		std::io::stdout(),
		EnterAlternateScreen,
		crossterm::cursor::Hide,
		crossterm::event::EnableMouseCapture
	)
	.map_err(|e| {
		WrappedErr(
			format!(
				"Couldn't enter the alternate screen and hide the cursor for proper presentation: {e}"
			)
			.into()
		)
	})?;
	TERM_INITIALIZED.store(true, Ordering::SeqCst);

	// We need to create `picker` on this thread because if we create it on the `renderer` thread,
	// it messes up something with user input. Input never makes it to the crossterm thing
	let picker = Picker::from_query_stdio()
		.or_else(|e| match e {
			ratatui_image::errors::Errors::NoFontSize if
				window_size.width != 0
				&& window_size.height != 0
				&& window_size.columns != 0
				&& window_size.rows != 0 =>
			{
				// the 'equivalent' that is suggested instead is not the same. We need to keep
				// calling this.
				#[expect(deprecated)]
				Ok(Picker::from_fontsize(FontSize { width: cell_width_px, height: cell_height_px }))
			},
			ratatui_image::errors::Errors::NoFontSize => Err(WrappedErr(
				"Unable to detect your terminal's font size; this is an issue with your terminal emulator.\nPlease use a different terminal emulator or report this bug to tdf.".into()
			)),
			e => Err(WrappedErr(format!("Couldn't get the necessary information to set up images: {e}").into()))
		})?;

	let prerender = flags
		.prerender
		.and_then(NonZeroUsize::new)
		.map_or(PrerenderLimit::All, PrerenderLimit::Limited);

	let font_size = picker.font_size();
	let kb_enhanced = supports_keyboard_enhancement().unwrap_or(false);

	let mut ev_stream = crossterm::event::EventStream::new();
	let is_kitty = picker.protocol_type() == ProtocolType::Kitty;
	let shms_work = is_kitty && do_shms_work(&mut ev_stream).await;

	let backend = CrosstermBackend::new(std::io::stdout());
	let mut term = Terminal::new(backend).map_err(|e| {
		WrappedErr(format!("Couldn't set up crossterm's terminal backend: {e}").into())
	})?;

	enable_raw_mode().map_err(|e| {
		WrappedErr(
			format!("Can't enable raw mode, which is necessary to receive input: {e}").into()
		)
	})?;

	if kb_enhanced
		&& execute!(
			std::io::stdout(),
			PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
		)
		.is_ok()
	{
		set_keyboard_enhancement_enabled(true);
	}

	let mut fullscreen = flags.fullscreen;
	let mut current_invert = flags.invert;
	let mut current_max_wide = flags.max_wide;
	let mut first_open = true;

	loop {
		let initial_page = if first_open && flags.no_resume {
			0
		} else {
			state_store
				.as_ref()
				.and_then(|store| store.load_page(&path))
				.unwrap_or(0)
		};
		first_open = false;

		let (watch_to_render_tx, render_rx) = flume::unbounded();
		let to_renderer = watch_to_render_tx.clone();

		let (render_tx, tui_rx) = flume::unbounded();
		let watch_to_tui_tx = render_tx.clone();

		let mut watcher = notify::recommended_watcher(on_notify_ev(
			watch_to_tui_tx,
			watch_to_render_tx,
			path.file_name()
				.ok_or_else(|| WrappedErr("Path does not have a last component??".into()))?
				.to_owned(),
			flags
				.reload_delay
				.map_or(DEFAULT_DEBOUNCE_DELAY, Duration::from_millis)
		))
		.map_err(|e| WrappedErr(format!("Couldn't start watching the provided file: {e}").into()))?;

		// So we have to watch the parent directory of the file that we are interested in because the
		// `notify` library works on inodes, and if the file is deleted, that inode is gone as well,
		// and then the notify library just gives up on trying to watch for the file reappearing.
		watcher
			.watch(
				path.parent().expect("The root directory is not a PDF"),
				RecursiveMode::NonRecursive
			)
			.map_err(|e| WrappedErr(format!("Can't watch the provided file: {e}").into()))?;

		// We need to use the thread::spawn API so that this exists in a thread not owned by tokio,
		// since the methods we call in `start_rendering` will panic if called in an async context
		let file_path = path.clone();
		let render_invert = current_invert;
		let render_max_wide = current_max_wide;
		std::thread::spawn(move || {
			renderer::start_rendering(
				&file_path,
				render_tx,
				render_rx,
				cell_height_px,
				cell_width_px,
				prerender,
				colors,
				initial_page,
				render_invert,
				render_max_wide
			)
		});

		let (to_converter, from_main) = flume::unbounded();
		let (to_main, from_converter) = flume::unbounded();

		tokio::spawn(run_conversion_loop(
			to_main,
			from_main,
			picker.clone(),
			20,
			shms_work,
			initial_page
		));

		let file_name = path.file_name().map_or_else(
			|| "Unknown file".into(),
			|n| n.to_string_lossy().to_string()
		);
		let live_state = Arc::new(RwLock::new(LiveViewerState::new(
			path.clone(),
			file_name.clone(),
			initial_page
		)));
		let (remote_tx, remote_rx) = flume::unbounded();
		let ipc_handle = ipc::start_default_server(live_state.clone(), remote_tx);

		let tui = Tui::new(
			file_name,
			current_max_wide,
			flags.r_to_l,
			is_kitty,
			initial_page
		);

		if is_kitty {
			run_action(
				Action::Delete(DeleteConfig {
					effect: ClearOrDelete::Delete,
					which: WhichToDelete::IdRange(NonZeroU32::new(1).unwrap()..=NonZeroU32::MAX)
				}),
				&mut ev_stream
			)
			.await
			.map_err(|e| {
				WrappedErr(format!("Couldn't delete all previous images from memory: {e}").into())
			})?;
		}

		let main_area = Tui::main_layout(&term.get_frame(), fullscreen);
		to_renderer
			.send(RenderNotif::Area(main_area.page_area))
			.map_err(|e| {
				WrappedErr(
					format!("Couldn't inform the rendering thread of the available area: {e}")
						.into()
				)
			})?;

		let tui_rx = tui_rx.into_stream();
		let from_converter = from_converter.into_stream();
		let remote_rx = remote_rx.into_stream();

		let exit = enter_redraw_loop(
			&mut ev_stream,
			to_renderer,
			tui_rx,
			to_converter,
			from_converter,
			remote_rx,
			&mut fullscreen,
			&mut current_invert,
			&mut current_max_wide,
			tui,
			&mut term,
			main_area,
			font_size,
			state_store.as_ref(),
			reading_list_path.as_deref(),
			&path,
			&live_state
		)
		.await
		.map_err(|e| {
			WrappedErr(
				format!(
					"An unexpected error occurred while communicating between different parts of tdf: {e}"
				)
				.into()
			)
		})?;

		drop(ipc_handle);
		drop(watcher);

		match exit {
			LoopExit::Quit => break,
			LoopExit::SwitchFile(next_file) => {
				path = next_file.canonicalize().unwrap_or(next_file);
			}
		}
	}

	drop(maybe_logger);
	Ok(())
}

enum LoopExit {
	Quit,
	SwitchFile(PathBuf)
}

fn run_ctl_command(
	action: &str,
	pid: Option<u32>,
	arg: Option<&Path>,
	reading_list_override: Option<&Path>
) -> Result<(), WrappedErr> {
	let arg_str = arg.and_then(Path::to_str);

	match action {
		"list" => {
			let instances = ipc::list_instances();
			let arr = JsonValue::Array(
				instances
					.iter()
					.map(ipc::InstanceStatus::to_json)
					.collect()
			);
			println!("{}", arr.to_json_string());
			Ok(())
		}
		"status" => {
			let inst = ipc::resolve_instance(pid).map_err(|e| WrappedErr(e.into()))?;
			println!("{}", inst.to_json().to_json_string());
			Ok(())
		}
		"text" => {
			let inst = ipc::resolve_instance(pid).map_err(|e| WrappedErr(e.into()))?;
			let pages = match arg_str {
				Some(spec) => pdf_query::parse_page_spec(spec).map_err(|e| WrappedErr(e.into()))?,
				None => inst.visible_pages
			};
			let extracted = pdf_query::extract_pages_text(&inst.file_path, &pages)
				.map_err(|e| WrappedErr(e.into()))?;
			for (page_num, text) in extracted {
				println!("--- Page {page_num} ---\n{}", text.trim());
			}
			Ok(())
		}
		"toc" => {
			let inst = ipc::resolve_instance(pid).map_err(|e| WrappedErr(e.into()))?;
			let (_, toc) = pdf_query::extract_toc_from_file(&inst.file_path)
				.map_err(|e| WrappedErr(e.into()))?;
			if toc.is_empty() {
				println!("No embedded Table of Contents in {}", inst.file_name);
			} else {
				for entry in toc {
					let indent = "  ".repeat(entry.depth);
					println!("{indent}{} (p. {})", entry.title, entry.page + 1);
				}
			}
			Ok(())
		}
		"search" => {
			let inst = ipc::resolve_instance(pid).map_err(|e| WrappedErr(e.into()))?;
			let query = arg_str.ok_or_else(|| {
				WrappedErr("Usage: tdf --ctl search <query>".into())
			})?;
			let hits = pdf_query::fuzzy_search_pdf(&inst.file_path, query, 25)
				.map_err(|e| WrappedErr(e.into()))?;
			for hit in hits {
				println!("p. {}: {}", hit.page, hit.line);
			}
			Ok(())
		}
		"image" => {
			let inst = ipc::resolve_instance(pid).map_err(|e| WrappedErr(e.into()))?;
			let page_num = inst.visible_pages.first().copied().unwrap_or(inst.current_page);
			let png = pdf_query::render_page_to_png(&inst.file_path, page_num, 144.0)
				.map_err(|e| WrappedErr(e.into()))?;
			let out_path = arg.map_or_else(
				|| env::temp_dir().join(format!("tdf_{}_p{page_num}.png", inst.pid)),
				Path::to_path_buf
			);
			fs::write(&out_path, png)
				.map_err(|e| WrappedErr(format!("Failed to write PNG: {e}").into()))?;
			println!("{}", out_path.display());
			Ok(())
		}
		"goto" => {
			let inst = ipc::resolve_instance(pid).map_err(|e| WrappedErr(e.into()))?;
			let page = arg_str
				.and_then(|s| s.parse::<usize>().ok())
				.ok_or_else(|| WrappedErr("Usage: tdf --ctl goto <1-based page>".into()))?;
			let landed =
				ipc::send_goto(&inst.socket_path, page).map_err(|e| WrappedErr(e.into()))?;
			println!("Jumped {} to page {landed}", inst.file_name);
			Ok(())
		}
		"highlight" => {
			let inst = ipc::resolve_instance(pid).map_err(|e| WrappedErr(e.into()))?;
			let query = arg_str.unwrap_or("");
			ipc::send_search(&inst.socket_path, query).map_err(|e| WrappedErr(e.into()))?;
			if query.is_empty() {
				println!("Cleared search highlights in {}", inst.file_name);
			} else {
				println!("Highlighted '{query}' in {}", inst.file_name);
			}
			Ok(())
		}
		"reading-list" => {
			let path = reading_list::resolve_reading_list_path(reading_list_override)
				.ok_or_else(|| WrappedErr("No reading list file found".into()))?;
			let items = reading_list::load_reading_list(&path)
				.map_err(|e| WrappedErr(format!("Failed to load reading list: {e}").into()))?;
			for item in items {
				if let Some(q) = arg_str
					&& tdf::fuzzy::fuzzy_match_title(q, &format!("{} {}", item.title, item.section))
						.is_none()
				{
					continue;
				}
				let box_str = if item.checked { "[x]" } else { "[ ]" };
				println!(
					"{box_str} [{}] {} ({}) — {}",
					item.kind.badge(),
					item.title,
					item.section,
					item.url
				);
			}
			Ok(())
		}
		"reading-add" => {
			let spec = arg_str.ok_or_else(|| {
				WrappedErr("Usage: tdf --ctl reading-add \"<title>|<url>|[section]\"".into())
			})?;
			let mut parts = spec.splitn(3, '|');
			let (Some(title), Some(url)) = (parts.next(), parts.next()) else {
				return Err(WrappedErr(
					"Usage: tdf --ctl reading-add \"<title>|<url>|[section]\"".into()
				));
			};
			let section = parts.next();
			let path = reading_list::resolve_or_default_reading_list_path(reading_list_override)
				.ok_or_else(|| WrappedErr("Could not determine reading list path".into()))?;
			let added = reading_list::add_item(&path, title, url, section)
				.map_err(|e| WrappedErr(e.into()))?;
			println!(
				"Added '{}' under '{}' in {}",
				added.title,
				added.section,
				path.display()
			);
			Ok(())
		}
		"reading-archive" => {
			let path = reading_list::resolve_reading_list_path(reading_list_override)
				.ok_or_else(|| WrappedErr("No reading list file found".into()))?;
			if let Some(q) = arg_str.filter(|s| !s.is_empty() && *s != "all") {
				let items = reading_list::load_reading_list(&path)
					.map_err(|e| WrappedErr(format!("Failed to load reading list: {e}").into()))?;
				let found = reading_list::find_item(&items, q)
					.ok_or_else(|| WrappedErr(format!("No reading list item matched '{q}'").into()))?;
				let (item, archive_path) = reading_list::archive_item(&path, found.line_index)
					.map_err(|e| WrappedErr(e.into()))?;
				println!("Archived '{}' -> {}", item.title, archive_path.display());
			} else {
				let (archived, archive_path) =
					reading_list::archive_all_read(&path).map_err(|e| WrappedErr(e.into()))?;
				println!(
					"Archived {} read item(s) -> {}",
					archived.len(),
					archive_path.display()
				);
			}
			Ok(())
		}
		other => Err(WrappedErr(
			format!(
				"Unknown --ctl action '{other}'. Supported actions: status, list, text, toc, search, image, goto, highlight, reading-list, reading-add, reading-archive"
			)
			.into()
		))
	}
}

fn save_position(
	state_store: Option<&StateStore>,
	path: &Path,
	page: usize,
	last_saved_page: &mut Option<usize>
) {
	if *last_saved_page == Some(page) {
		return;
	}
	if let Some(store) = state_store {
		if let Err(e) = store.save_page(path, page) {
			log::warn!("Couldn't save reading position for {}: {e}", path.display());
		} else {
			*last_saved_page = Some(page);
		}
	}
}

// oh shut up clippy who cares
#[expect(clippy::too_many_arguments)]
async fn enter_redraw_loop(
	ev_stream: &mut EventStream,
	to_renderer: Sender<RenderNotif>,
	mut tui_rx: RecvStream<'_, Result<RenderInfo, RenderError>>,
	to_converter: Sender<ConverterMsg>,
	mut from_converter: RecvStream<'_, Result<ConvertedPage, RenderError>>,
	mut remote_rx: RecvStream<'_, RemoteCommand>,
	fullscreen: &mut bool,
	current_invert: &mut bool,
	current_max_wide: &mut Option<NonZeroUsize>,
	mut tui: Tui,
	term: &mut Terminal<CrosstermBackend<Stdout>>,
	mut main_area: tdf::tui::RenderLayout,
	font_size: FontSize,
	state_store: Option<&StateStore>,
	reading_list_path: Option<&Path>,
	doc_path: &Path,
	live_state: &Arc<RwLock<LiveViewerState>>
) -> Result<LoopExit, Box<dyn Error>> {
	let mut kitty_z_idx = i32::MIN;
	let mut last_saved_page = None;

	loop {
		let mut needs_redraw = true;
		let next_ev = ev_stream.next().fuse();
		tokio::select! {
			// First we check if we have any keystrokes
			Some(ev) = next_ev => {
				// If we can't get user input, just crash.
				let ev = ev.expect("Couldn't get any user input");

				match tui.handle_event(&ev) {
					None => needs_redraw = false,
					Some(action) => match action {
						InputAction::Redraw => (),
						InputAction::QuitApp => {
							save_position(state_store, doc_path, tui.page, &mut last_saved_page);
							return Ok(LoopExit::Quit);
						}
						InputAction::OpenFilePicker => {
							save_position(state_store, doc_path, tui.page, &mut last_saved_page);
							if tui.is_kitty() {
								let _ = display_kitty_images(
									KittyDisplay::ClearImages,
									ev_stream,
									&mut kitty_z_idx
								)
								.await;
							}
							let recent = state_store
								.map(StateStore::recent_entries)
								.unwrap_or_default();
							if let Some(chosen) = recent_picker::pick_recent_file_in_viewer(
								term,
								ev_stream,
								&recent,
								reading_list_path,
								PickerTab::Recent
							)
							.await?
							{
								let canonical = chosen.canonicalize().unwrap_or(chosen);
								if canonical != doc_path {
									return Ok(LoopExit::SwitchFile(canonical));
								}
							}
							tui.mark_needs_redraw();
						}
						InputAction::JumpingToPage(page) => {
							save_position(state_store, doc_path, page, &mut last_saved_page);
							if let Ok(mut s) = live_state.write() {
								s.current_page = page;
								s.touch();
							}
							to_renderer.send(RenderNotif::JumpToPage(page))?;
							to_converter.send(ConverterMsg::GoToPage(page))?;
						}
						InputAction::JumpAndSearch { page, term } => {
							save_position(state_store, doc_path, page, &mut last_saved_page);
							if let Ok(mut s) = live_state.write() {
								s.current_page = page;
								s.search_term = (!term.is_empty()).then(|| term.clone());
								s.touch();
							}
							to_renderer.send(RenderNotif::JumpToPage(page))?;
							to_converter.send(ConverterMsg::GoToPage(page))?;
							to_renderer.send(RenderNotif::Search(term))?;
						}
						InputAction::Search(term) => {
							if let Ok(mut s) = live_state.write() {
								s.search_term = (!term.is_empty()).then(|| term.clone());
								s.touch();
							}
							to_renderer.send(RenderNotif::Search(term))?;
						}
						InputAction::RequestTextIndex => {
							to_renderer.send(RenderNotif::IndexText)?;
						}
						InputAction::Invert => {
							*current_invert = !*current_invert;
							to_renderer.send(RenderNotif::Invert)?;
						}
						InputAction::Rotate => to_renderer.send(RenderNotif::Rotate)?,
						InputAction::Fullscreen => *fullscreen = !*fullscreen,
						InputAction::SetMaxWide(max_wide) => {
							*current_max_wide = max_wide;
							to_renderer.send(RenderNotif::SwitchFitOrFill(tdf::FitOrFill::Fit))?;
							to_renderer.send(RenderNotif::SetMaxWide(max_wide))?;
						}
						InputAction::SwitchRenderZoom(f_or_f) => {
							to_renderer.send(RenderNotif::SwitchFitOrFill(f_or_f)).unwrap();
						}
					}
				}
			},
			Some(remote_cmd) = remote_rx.next() => {
				match remote_cmd {
					RemoteCommand::JumpToPage(page) => {
						let target = tui.jump_to_page_remote(page);
						save_position(state_store, doc_path, target, &mut last_saved_page);
						if let Ok(mut s) = live_state.write() {
							s.current_page = target;
							s.touch();
						}
						to_renderer.send(RenderNotif::JumpToPage(target))?;
						to_converter.send(ConverterMsg::GoToPage(target))?;
					}
					RemoteCommand::Search(term) => {
						tui.start_search_remote(term.clone());
						if let Ok(mut s) = live_state.write() {
							s.search_term = (!term.is_empty()).then(|| term.clone());
							s.touch();
						}
						to_renderer.send(RenderNotif::Search(term))?;
					}
				}
			}
			Some(renderer_msg) = tui_rx.next() => {
				match renderer_msg {
					Ok(render_info) => match render_info {
						RenderInfo::NumPages(num) => {
							tui.set_n_pages(num);
							save_position(state_store, doc_path, tui.page, &mut last_saved_page);
							if let Ok(mut s) = live_state.write() {
								s.total_pages = num;
								s.current_page = tui.page;
								s.touch();
							}
							to_converter.send(ConverterMsg::NumPages(num))?;
						}
						RenderInfo::Toc(toc) => {
							if let Ok(mut s) = live_state.write() {
								s.toc.clone_from(&toc);
							}
							tui.set_toc(toc);
						}
						RenderInfo::PageLinesBatch(batch) => {
							if !tui.add_page_lines_batch(batch) {
								needs_redraw = false;
							}
						}
						RenderInfo::Page(info) => {
							tui.got_num_results_on_page(info.page_num, info.result_rects.len());
							to_converter.send(ConverterMsg::AddImg(info))?;
						},
						RenderInfo::Reloaded => tui.set_msg(MessageSetting::Some(BottomMessage::Reloaded)),
						RenderInfo::SearchResults { page_num, num_results } =>
							tui.got_num_results_on_page(page_num, num_results),
					},
					Err(e) => tui.show_error(e),
				}
			}
			Some(img_res) = from_converter.next() => {
				match img_res {
					Ok(ConvertedPage { page, num, num_results }) => {
						tui.page_ready(page, num, num_results);
						if num == tui.page {
							needs_redraw = true;
						}
					},
					Err(e) => tui.show_error(e),
				}
			},
		};

		let new_area = Tui::main_layout(&term.get_frame(), *fullscreen);
		if new_area != main_area {
			main_area = new_area;
			to_renderer.send(RenderNotif::Area(main_area.page_area))?;
			needs_redraw = true;
		}

		if needs_redraw {
			let mut to_display = KittyDisplay::NoChange;
			term.draw(|f| {
				to_display = tui.render(f, &main_area, font_size);
			})?;

			let maybe_err = display_kitty_images(to_display, ev_stream, &mut kitty_z_idx).await;

			if let Ok(mut s) = live_state.write() {
				s.current_page = tui.page;
				s.pages_shown = tui.pages_shown();
			}

			if let Err(DisplayErr {
				failed_pages,
				user_facing_err,
				source
			}) = maybe_err
			{
				match source {
					// This is the error that kitty & ghostty provide us when they delete an
					// image due to memory constraints, so if we get it, we just fix it by
					// re-rendering so it don't display it to the user
					//
					// [TODO] maybe when we detect that an image was deleted, we probe the
					// terminal for the pages around it to see if they were deleted too and if
					// they were, we re-render them? idk
					DisplayErrSource::Transmission(TransmitError::Terminal(
						TerminalError::NoEntity(_)
					)) => (),
					_ => tui.set_msg(MessageSetting::Some(BottomMessage::Error(format!(
						"{user_facing_err}: {source}"
					))))
				}

				for page_num in failed_pages {
					tui.page_failed_display(page_num);
					// So that they get re-rendered and sent over again
					to_renderer.send(RenderNotif::PageNeedsReRender(page_num))?;
				}
			}

			execute!(stdout().lock(), EndSynchronizedUpdate)?;
		}
	}
}

fn on_notify_ev(
	to_tui_tx: flume::Sender<Result<RenderInfo, RenderError>>,
	to_render_tx: flume::Sender<RenderNotif>,
	file_name: OsString,
	debounce_delay: Duration
) -> impl Fn(notify::Result<Event>) {
	let last_event: Mutex<Result<(), RenderError>> = Mutex::new(Ok(()));
	let last_event = Arc::new(last_event);

	let debouncer = EventDebouncer::new(debounce_delay, {
		let last_event = last_event.clone();
		move |()| {
			let event = mem::replace(&mut *last_event.lock().unwrap(), Ok(()));
			match event {
				// This shouldn't fail to send unless the receiver gets disconnected. If that's
				// happened, then like the main thread has panicked or something, so it doesn't matter
				// we don't handle the error here.
				Ok(()) => to_render_tx.send(RenderNotif::Reload).unwrap(),
				// If we get an error here, and then an error sending, everything's going wrong. Just give
				// up lol.
				Err(e) => to_tui_tx.send(Err(e)).unwrap()
			}
		}
	});

	move |res| {
		let event = match res {
			Err(e) => Err(RenderError::Notify(e)),

			// TODO: Should we match EventKind::Rename and propogate that so that the other parts of the
			// process know that too? Or should that be
			Ok(ev) => {
				// We only watch the parent directory (see the comment above `watcher.watch` in `fn
				// main`) so we need to filter out events to only ones that pertain to the single file
				// we care about
				if !ev
					.paths
					.iter()
					.any(|path| path.file_name().is_some_and(|f| f == file_name))
				{
					return;
				}

				match ev.kind {
					EventKind::Access(_) => return,
					EventKind::Remove(_) => Err(RenderError::Converting("File was deleted".into())),
					EventKind::Other
					| EventKind::Any
					| EventKind::Create(_)
					| EventKind::Modify(_) => Ok(())
				}
			}
		};
		*last_event.lock().unwrap() = event;
		debouncer.put(());
	}
}

fn parse_color_to_i32(cs: &str) -> Result<i32, csscolorparser::ParseColorError> {
	let color = csscolorparser::parse(cs)?;
	let [r, g, b, _] = color.to_rgba8();
	Ok(i32::from_be_bytes([0, r, g, b]))
}

fn is_bright_color(rgb: i32) -> bool {
	let [_, r, g, b] = rgb.to_be_bytes();
	// Fast integer luminance approximation (ITU-R BT.601)
	let luma = (u32::from(r) * 299 + u32::from(g) * 587 + u32::from(b) * 114) / 1000;
	luma >= 140
}

fn query_terminal_colors(query_fg: bool) -> (Option<i32>, Option<i32>) {
	if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
		return (None, None);
	}

	let Ok(()) = enable_raw_mode() else {
		return (None, None);
	};

	struct RawModeGuard;
	impl Drop for RawModeGuard {
		fn drop(&mut self) {
			let _ = disable_raw_mode();
		}
	}
	let _guard = RawModeGuard;

	let stdin = std::io::stdin();
	let mut handle = stdin.lock();

	let fg = query_fg
		.then(|| query_osc_color(10, &mut handle))
		.flatten();
	let bg = query_osc_color(11, &mut handle);
	drop(handle);

	(fg, bg)
}

#[cfg(unix)]
fn stdin_ready_within(fd: std::os::fd::RawFd, timeout_ms: i32) -> bool {
	#[repr(C)]
	struct PollFd {
		fd: i32,
		events: i16,
		revents: i16
	}
	const POLLIN: i16 = 0x0001;

	unsafe extern "C" {
		fn poll(fds: *mut PollFd, nfds: u32, timeout: i32) -> i32;
	}

	let mut pfd = PollFd {
		fd,
		events: POLLIN,
		revents: 0
	};
	// SAFETY: `pfd` is a valid pointer to a single initialized `PollFd` struct for the duration of the call.
	let res = unsafe { poll(&raw mut pfd, 1, timeout_ms) };
	res > 0 && (pfd.revents & POLLIN) != 0
}

fn query_osc_color(osc: u8, handle: &mut std::io::StdinLock<'_>) -> Option<i32> {
	print!("\x1b]{osc};?\x1b\\");
	std::io::stdout().flush().ok()?;

	// Response looks like "\x1b]11;rgb:rrrr/gggg/bbbb\x1b\\" (ST) or "\x1b]11;rgb:rr/gg/bb\x07" (BEL).
	// Read with a short timeout so terminals that do not support OSC 10/11 never hang.
	let mut buf = Vec::with_capacity(32);
	let mut byte = [0u8; 1];

	#[cfg(unix)]
	let fd = {
		use std::os::fd::AsRawFd as _;
		handle.as_raw_fd()
	};

	while buf.len() < 64 {
		#[cfg(unix)]
		if !stdin_ready_within(fd, 150) {
			break;
		}
		if handle.read_exact(&mut byte).is_err() {
			break;
		}
		buf.push(byte[0]);
		if byte[0] == 0x07 || (buf.len() >= 2 && buf[buf.len() - 2] == 0x1b && byte[0] == b'\\') {
			break;
		}
	}

	osc_response_to_color(&buf)
}

fn osc_response_to_color(response: &[u8]) -> Option<i32> {
	fn parse_channel(component: &[u8]) -> Option<u8> {
		if component.is_empty() {
			return None;
		}
		let mut value = 0u32;
		for &b in component {
			let digit = match b {
				b'0'..=b'9' => u32::from(b - b'0'),
				b'A'..=b'F' => u32::from(b - b'A' + 10),
				b'a'..=b'f' => u32::from(b - b'a' + 10),
				_ => return None
			};
			value = (value << 4) | digit;
		}
		let scaled = match component.len() {
			1 => value * 17,
			2 => value,
			3 => value >> 4,
			4 => value >> 8,
			_ => return None
		};
		u8::try_from(scaled).ok()
	}

	// Find `rgb:` inside the OSC response payload.
	let rgb_pos = response.windows(4).position(|w| w == b"rgb:")?;
	let payload = &response[rgb_pos + 4..];
	let end = payload
		.iter()
		.position(|&b| b == 0x07 || b == 0x1b)
		.unwrap_or(payload.len());
	let mut parts = payload[..end].split(|&b| b == b'/');

	let r = parse_channel(parts.next()?)?;
	let g = parse_channel(parts.next()?)?;
	let b = parse_channel(parts.next()?)?;

	Some(i32::from_be_bytes([0, r, g, b]))
}

fn get_font_size_through_stdio() -> Result<(u16, u16), WrappedErr> {
	// send the command code to get the terminal window size
	print!("\x1b[14t");
	std::io::stdout().flush().unwrap();

	// we need to enable raw mode here since this bit of output won't print a newline; it'll
	// just print the info it wants to tell us. So we want to get all characters as they come
	enable_raw_mode().map_err(|e| {
		WrappedErr(
			format!("Can't enable raw mode, which is necessary to receive input: {e}").into()
		)
	})?;

	// read in the returned size until we hit a 't' (which indicates to us it's done)
	let input_vec = BufReader::new(std::io::stdin())
		.bytes()
		.filter_map(Result::ok)
		.take_while(|b| *b != b't')
		.collect::<Vec<_>>();

	// and then disable raw mode again in case we return an error in this next section
	disable_raw_mode().map_err(|e| {
		WrappedErr(format!("Can't put the terminal back into a normal input state: {e}").into())
	})?;

	let input_line = String::from_utf8(input_vec).map_err(|e| {
		WrappedErr(
			format!(
				"The terminal responded to our request for its font size by providing non-utf8 data: {e}"
			)
			.into()
		)
	})?;
	let input_line = input_line
		.trim_start_matches("\x1b[4")
		.trim_start_matches(';');

	// it should input it to us as `\e[4;<height>;<width>t`, so we need to split to get the h/w
	// ignore the first val
	let mut splits = input_line.split([';', 't']);

	let (Some(h), Some(w)) = (splits.next(), splits.next()) else {
		return Err(WrappedErr(
			format!("Terminal responded with unparseable size response '{input_line}'").into()
		));
	};

	let h = h.parse::<u16>().map_err(|e| {
		WrappedErr(
			format!(
				"Your terminal said its height is {h}, but that is not a 16-bit unsigned integer: {e}"
			)
			.into()
		)
	})?;
	let w = w.parse::<u16>().map_err(|e| {
		WrappedErr(
			format!(
				"Your terminal said its width is {w}, but that is not a 16-bit unsigned integer: {e}"
			)
			.into()
		)
	})?;

	Ok((w, h))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn osc_response_parsing() {
		fn eq(bytes: &[u8], r: u8, g: u8, b: u8) {
			let resp = osc_response_to_color(bytes);
			assert_eq!(
				resp,
				Some(i32::from_be_bytes([0, r, g, b])),
				"OSC response should parse RGB channels accurately"
			);
		}

		eq(b"\x1b]10;rgb:11/22/33\x1b\\", 0x11, 0x22, 0x33);
		eq(b"\x1b]11;rgb:aa11/23bf/fff0\x1b\\", 0xaa, 0x23, 0xff);
		eq(b"\x1b]11;rgb:1e1e/1e1e/2e2e\x07", 0x1e, 0x1e, 0x2e);
	}
}
