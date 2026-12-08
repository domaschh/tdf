use core::fmt::Write as _;
use std::{
	env, fs, io,
	path::{Path, PathBuf},
	process::{Command, Stdio},
	time::{SystemTime, UNIX_EPOCH}
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceKind {
	/// Direct PDF link (downloaded and opened natively in `tdf`).
	Pdf,
	/// Web article / blog post / documentation (rendered via headless Chrome or MuPDF to a cached PDF).
	Article,
	/// Interactive tool, video, or gated web app best opened directly in the browser.
	BrowserPreferred
}

impl ResourceKind {
	#[must_use]
	pub const fn badge(self) -> &'static str {
		match self {
			Self::Pdf => "pdf",
			Self::Article => "blog",
			Self::BrowserPreferred => "web"
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadingItem {
	pub line_index: usize,
	pub checked: bool,
	pub section: String,
	pub title: String,
	pub url: String,
	pub kind: ResourceKind,
	pub cached_pdf: Option<PathBuf>
}

/// Resolves the reading list Markdown path:
/// 1. Explicit override (`--reading-list`)
/// 2. `TDF_READING_LIST` environment variable
/// 3. `$XDG_CONFIG_HOME/tdf/reading_list.md` or `$HOME/.config/tdf/reading_list.md` (if present)
/// 4. `$HOME/Documents/Reading_Roadmap/01_BLOGS_AND_ARTICLES.md` (if present)
#[must_use]
pub fn resolve_reading_list_path(explicit: Option<&Path>) -> Option<PathBuf> {
	if let Some(p) = explicit {
		return Some(p.to_path_buf());
	}

	if let Some(env_path) = env::var_os("TDF_READING_LIST").filter(|v| !v.is_empty()) {
		let p = PathBuf::from(env_path);
		if p.is_file() {
			return Some(p);
		}
	}

	if let Some(xdg) = env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
		let p = PathBuf::from(xdg).join("tdf").join("reading_list.md");
		if p.is_file() {
			return Some(p);
		}
	}

	if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
		let home = PathBuf::from(home);
		let candidates = [
			home.join(".config").join("tdf").join("reading_list.md"),
			home.join("Documents")
				.join("Reading_Roadmap")
				.join("01_BLOGS_AND_ARTICLES.md")
		];
		for candidate in candidates {
			if candidate.is_file() {
				return Some(candidate);
			}
		}
	}

	None
}

#[must_use]
pub fn default_cache_dir() -> Option<PathBuf> {
	if let Some(xdg) = env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
		return Some(PathBuf::from(xdg).join("tdf").join("cache"));
	}

	#[cfg(unix)]
	if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
		return Some(
			PathBuf::from(home)
				.join(".local")
				.join("state")
				.join("tdf")
				.join("cache")
		);
	}

	#[cfg(windows)]
	if let Some(app_data) = env::var_os("LOCALAPPDATA")
		.or_else(|| env::var_os("APPDATA"))
		.filter(|v| !v.is_empty())
	{
		return Some(PathBuf::from(app_data).join("tdf").join("cache"));
	}

	None
}

/// Loads all checkbox/URL items from a Markdown reading list file.
pub fn load_reading_list(path: &Path) -> io::Result<Vec<ReadingItem>> {
	let contents = fs::read_to_string(path)?;
	let cache_dir = default_cache_dir();
	Ok(parse_reading_list(&contents, cache_dir.as_deref()))
}

#[must_use]
pub fn parse_reading_list(contents: &str, cache_dir: Option<&Path>) -> Vec<ReadingItem> {
	let mut items = Vec::new();
	let mut current_h2 = String::new();
	let mut current_h3 = String::new();
	let mut in_frontmatter = false;

	for (line_index, line) in contents.lines().enumerate() {
		let trimmed = line.trim();

		if line_index == 0 && trimmed == "---" {
			in_frontmatter = true;
			continue;
		}
		if in_frontmatter {
			if trimmed == "---" {
				in_frontmatter = false;
			}
			continue;
		}

		if let Some(h2) = trimmed.strip_prefix("## ") {
			current_h2 = strip_markdown(h2);
			current_h3.clear();
			continue;
		}
		if let Some(h3) = trimmed.strip_prefix("### ") {
			current_h3 = strip_markdown(h3);
			continue;
		}

		let Some((checked, rest)) = parse_checkbox_prefix(trimmed) else {
			continue;
		};

		let Some((raw_title, url)) = extract_title_and_url(rest) else {
			continue;
		};

		let title = clean_title(&raw_title, &url);
		let section = if !current_h2.is_empty() && !current_h3.is_empty() {
			format!("{current_h2} / {current_h3}")
		} else if !current_h2.is_empty() {
			current_h2.clone()
		} else {
			current_h3.clone()
		};

		let kind = classify_url(&url);
		let cached_pdf = cache_dir
			.map(|dir| cache_path_for(dir, &title, &url))
			.filter(|p| p.is_file());

		items.push(ReadingItem {
			line_index,
			checked,
			section,
			title,
			url,
			kind,
			cached_pdf
		});
	}

	items
}

/// Resolves the reading list path for write operations: uses an existing list if found,
/// otherwise falls back to `$XDG_CONFIG_HOME/tdf/reading_list.md` or `~/.config/tdf/reading_list.md`.
#[must_use]
pub fn resolve_or_default_reading_list_path(explicit: Option<&Path>) -> Option<PathBuf> {
	if let Some(existing) = resolve_reading_list_path(explicit) {
		return Some(existing);
	}
	if let Some(env_path) = env::var_os("TDF_READING_LIST").filter(|v| !v.is_empty()) {
		return Some(PathBuf::from(env_path));
	}
	if let Some(xdg) = env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
		return Some(PathBuf::from(xdg).join("tdf").join("reading_list.md"));
	}
	env::var_os("HOME")
		.filter(|v| !v.is_empty())
		.map(|home| PathBuf::from(home).join(".config").join("tdf").join("reading_list.md"))
}

/// Computes the sibling archive file path for a reading list (e.g.
/// `01_BLOGS_AND_ARTICLES.md` -> `01_BLOGS_AND_ARTICLES_ARCHIVE.md`).
#[must_use]
pub fn archive_path_for(list_path: &Path) -> PathBuf {
	let stem = list_path
		.file_stem()
		.map_or_else(|| "reading_list".into(), |s| s.to_string_lossy());
	let ext = list_path
		.extension()
		.map_or_else(|| "md".into(), |e| e.to_string_lossy());
	list_path.with_file_name(format!("{stem}_ARCHIVE.{ext}"))
}

/// Finds a reading list item by exact URL first, then by best fuzzy title/section match.
#[must_use]
pub fn find_item<'a>(items: &'a [ReadingItem], query_or_url: &str) -> Option<&'a ReadingItem> {
	let needle = query_or_url.trim();
	if needle.is_empty() {
		return None;
	}
	if let Some(exact) = items.iter().find(|i| i.url.eq_ignore_ascii_case(needle)) {
		return Some(exact);
	}
	items
		.iter()
		.filter_map(|item| {
			let combined = format!("{} {} {}", item.title, item.section, item.url);
			crate::fuzzy::fuzzy_match_title(needle, &item.title)
				.map(|m| (m.score + 50, item))
				.or_else(|| {
					crate::fuzzy::fuzzy_match_title(needle, &combined).map(|m| (m.score, item))
				})
		})
		.max_by_key(|(score, _)| *score)
		.map(|(_, item)| item)
}

/// Adds a new unread item (`- [ ] **<title>** – <url>`) to `path` under an existing matching
/// `## ` section (if `section` matches) or a new section / `## Inbox`.
pub fn add_item(
	path: &Path,
	title: &str,
	url: &str,
	section: Option<&str>
) -> Result<ReadingItem, String> {
	let clean_t = title.trim();
	let clean_u = url.trim();
	if clean_t.is_empty() {
		return Err("Title cannot be empty".into());
	}
	if !is_http_url(clean_u) {
		return Err(format!("URL must start with http:// or https:// (got '{clean_u}')"));
	}

	let existing_contents = if path.is_file() {
		fs::read_to_string(path).map_err(|e| format!("Failed to read {}: {e}", path.display()))?
	} else {
		String::from("# Reading List\n")
	};

	let existing_items = parse_reading_list(&existing_contents, default_cache_dir().as_deref());
	if let Some(dup) = existing_items
		.iter()
		.find(|i| i.url.eq_ignore_ascii_case(clean_u))
	{
		return Err(format!(
			"URL is already in the reading list as '{}' (section: {})",
			dup.title, dup.section
		));
	}

	let line_ending = if existing_contents.contains("\r\n") {
		"\r\n"
	} else {
		"\n"
	};
	let mut lines: Vec<String> = existing_contents.lines().map(str::to_owned).collect();
	let new_entry = format!("- [ ] **{clean_t}** – {clean_u}");

	let requested_sec = section
		.map(str::trim)
		.filter(|s| !s.is_empty())
		.unwrap_or("Inbox");

	// Find all H2 sections (line index, cleaned heading text).
	let h2_headers: Vec<(usize, String)> = lines
		.iter()
		.enumerate()
		.filter_map(|(idx, line)| {
			line.trim()
				.strip_prefix("## ")
				.map(|h| (idx, strip_markdown(h)))
		})
		.collect();

	// Match an existing H2 section either by substring or fuzzy title match.
	let matched_h2 = h2_headers
		.iter()
		.find(|(_, name)| {
			name.eq_ignore_ascii_case(requested_sec)
				|| name
					.to_ascii_lowercase()
					.contains(&requested_sec.to_ascii_lowercase())
		})
		.or_else(|| {
			h2_headers
				.iter()
				.filter_map(|pair| {
					crate::fuzzy::fuzzy_match_title(requested_sec, &pair.1)
						.filter(|m| m.score >= 80)
						.map(|m| (m.score, pair))
				})
				.max_by_key(|(s, _)| *s)
				.map(|(_, pair)| pair)
		});

	if let Some(&(h2_idx, _)) = matched_h2 {
		// Insert right before the next H2 (or trailing `---` separator before the next H2).
		let next_h2 = h2_headers
			.iter()
			.find(|(idx, _)| *idx > h2_idx)
			.map_or(lines.len(), |(idx, _)| *idx);

		let mut insert_at = next_h2;
		while insert_at > h2_idx + 1 {
			let prev = lines[insert_at - 1].trim();
			if prev.is_empty() || prev == "---" {
				insert_at -= 1;
			} else {
				break;
			}
		}
		lines.insert(insert_at, new_entry);
	} else {
		if !lines.is_empty() && !lines.last().is_some_and(|l| l.trim().is_empty()) {
			lines.push(String::new());
		}
		lines.push("---".into());
		lines.push(String::new());
		lines.push(format!("## {requested_sec}"));
		lines.push(String::new());
		lines.push(new_entry);
	}

	let mut out = lines.join(line_ending);
	out.push_str(line_ending);
	atomic_write_text(path, &out).map_err(|e| format!("Failed to write {}: {e}", path.display()))?;

	let updated_items = parse_reading_list(&out, default_cache_dir().as_deref());
	updated_items
		.into_iter()
		.find(|i| i.url.eq_ignore_ascii_case(clean_u))
		.ok_or_else(|| "Item was written but could not be re-parsed".to_owned())
}

/// Sets a checkbox on `line_index` to a specific `checked` state atomically.
pub fn set_checked(path: &Path, line_index: usize, checked: bool) -> io::Result<bool> {
	let contents = fs::read_to_string(path)?;
	let line_ending = if contents.contains("\r\n") {
		"\r\n"
	} else {
		"\n"
	};
	let trailing_newline = contents.ends_with('\n');

	let mut lines: Vec<String> = contents.lines().map(str::to_owned).collect();
	let target = lines
		.get_mut(line_index)
		.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "line index out of range"))?;

	let replacement = if checked { "- [x]" } else { "- [ ]" };
	if let Some(pos) = target
		.find("- [ ]")
		.or_else(|| target.find("- [x]"))
		.or_else(|| target.find("- [X]"))
	{
		target.replace_range(pos..pos + 5, replacement);
	} else {
		return Err(io::Error::new(
			io::ErrorKind::InvalidData,
			"target line does not contain a markdown checkbox"
		));
	}

	let mut out = lines.join(line_ending);
	if trailing_newline {
		out.push_str(line_ending);
	}

	atomic_write_text(path, &out)?;
	Ok(checked)
}

/// Moves a single item at `line_index` out of `path` into `<stem>_ARCHIVE.md` (marked `[x]`).
pub fn archive_item(path: &Path, line_index: usize) -> Result<(ReadingItem, PathBuf), String> {
	let items = load_reading_list(path)
		.map_err(|e| format!("Failed to load {}: {e}", path.display()))?;
	let target = items
		.into_iter()
		.find(|i| i.line_index == line_index)
		.ok_or_else(|| format!("No reading list item found at line {line_index}"))?;

	let (archived, archive_path) = archive_lines(path, &[target])?;
	let item = archived
		.into_iter()
		.next()
		.ok_or_else(|| "Item was not archived".to_owned())?;
	Ok((item, archive_path))
}

/// Moves ALL checked `[x]` items out of `path` into `<stem>_ARCHIVE.md`.
pub fn archive_all_read(path: &Path) -> Result<(Vec<ReadingItem>, PathBuf), String> {
	let items = load_reading_list(path)
		.map_err(|e| format!("Failed to load {}: {e}", path.display()))?;
	let read_items: Vec<ReadingItem> = items.into_iter().filter(|i| i.checked).collect();
	if read_items.is_empty() {
		return Ok((Vec::new(), archive_path_for(path)));
	}
	archive_lines(path, &read_items)
}

fn archive_lines(
	list_path: &Path,
	to_archive: &[ReadingItem]
) -> Result<(Vec<ReadingItem>, PathBuf), String> {
	let contents = fs::read_to_string(list_path)
		.map_err(|e| format!("Failed to read {}: {e}", list_path.display()))?;
	let line_ending = if contents.contains("\r\n") {
		"\r\n"
	} else {
		"\n"
	};
	let trailing_newline = contents.ends_with('\n');

	let remove_indices: std::collections::HashSet<usize> =
		to_archive.iter().map(|i| i.line_index).collect();

	let mut remaining_lines = Vec::new();
	let mut archived_raw_lines: Vec<(String, String)> = Vec::new();
	let mut item_by_line: std::collections::HashMap<usize, &ReadingItem> = to_archive
		.iter()
		.map(|i| (i.line_index, i))
		.collect();

	for (idx, line) in contents.lines().enumerate() {
		if remove_indices.contains(&idx) {
			let mut checked_line = line.trim_start().to_owned();
			if let Some(pos) = checked_line.find("- [ ]") {
				checked_line.replace_range(pos..pos + 5, "- [x]");
			}
			let section = item_by_line
				.remove(&idx)
				.map_or_else(String::new, |i| i.section.clone());
			archived_raw_lines.push((section, checked_line));
		} else {
			remaining_lines.push(line.to_owned());
		}
	}

	let archive_path = archive_path_for(list_path);
	let mut archive_text = if archive_path.is_file() {
		fs::read_to_string(&archive_path)
			.map_err(|e| format!("Failed to read archive {}: {e}", archive_path.display()))?
	} else {
		String::from("# Archived Readings\n")
	};

	if !archive_text.ends_with('\n') && !archive_text.is_empty() {
		archive_text.push('\n');
	}
	let date_label = today_utc_date();
	let _ = write!(archive_text, "\n## Archived {date_label}\n\n");
	for (section, raw_line) in archived_raw_lines {
		if section.is_empty() {
			archive_text.push_str(&raw_line);
		} else {
			let _ = write!(archive_text, "{raw_line} *(from: {section})*");
		}
		archive_text.push('\n');
	}

	// Write archive first so items are never lost if anything fails.
	atomic_write_text(&archive_path, &archive_text)
		.map_err(|e| format!("Failed to write archive {}: {e}", archive_path.display()))?;

	let mut remaining_out = remaining_lines.join(line_ending);
	if trailing_newline && !remaining_out.is_empty() {
		remaining_out.push_str(line_ending);
	}
	atomic_write_text(list_path, &remaining_out)
		.map_err(|e| format!("Failed to update {}: {e}", list_path.display()))?;

	let archived_items: Vec<ReadingItem> = to_archive
		.iter()
		.cloned()
		.map(|mut item| {
			item.checked = true;
			item
		})
		.collect();

	Ok((archived_items, archive_path))
}

fn atomic_write_text(path: &Path, contents: &str) -> io::Result<()> {
	if let Some(parent) = path.parent()
		&& !parent.as_os_str().is_empty()
	{
		fs::create_dir_all(parent)?;
	}
	let pid = std::process::id();
	let nanos = now_nanos();
	let file_name = path
		.file_name()
		.map_or_else(|| "reading_list.md".into(), |n| n.to_string_lossy());
	let tmp_path = path.with_file_name(format!(".{file_name}.{pid}.{nanos}.tmp"));

	if let Err(err) = fs::write(&tmp_path, contents) {
		let _ = fs::remove_file(&tmp_path);
		return Err(err);
	}
	if let Err(err) = fs::rename(&tmp_path, path) {
		let _ = fs::remove_file(&tmp_path);
		return Err(err);
	}
	Ok(())
}

fn today_utc_date() -> String {
	// Civil-from-days algorithm (Howard Hinnant) — zero external dependencies.
	let secs = SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap_or_default()
		.as_secs();
	let z = (secs / 86_400) as i64 + 719_468;
	let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
	let doe = (z - era * 146_097) as u64;
	let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
	let y = (yoe as i64) + era * 400;
	let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
	let mp = (5 * doy + 2) / 153;
	let d = doy - (153 * mp + 2) / 5 + 1;
	let m = if mp < 10 { mp + 3 } else { mp - 9 };
	let year = y + i64::from(m <= 2);
	format!("{year:04}-{m:02}-{d:02}")
}

/// Flips `- [ ]` <-> `- [x]` on `line_index` in `path` atomically, preserving all other lines.
pub fn toggle_checked(path: &Path, line_index: usize) -> io::Result<bool> {
	let contents = fs::read_to_string(path)?;
	let line_ending = if contents.contains("\r\n") {
		"\r\n"
	} else {
		"\n"
	};
	let trailing_newline = contents.ends_with('\n');

	let mut lines: Vec<String> = contents.lines().map(str::to_owned).collect();
	let target = lines
		.get_mut(line_index)
		.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "line index out of range"))?;

	let new_checked = if let Some(pos) = target.find("- [ ]") {
		target.replace_range(pos..pos + 5, "- [x]");
		true
	} else if let Some(pos) = target.find("- [x]").or_else(|| target.find("- [X]")) {
		target.replace_range(pos..pos + 5, "- [ ]");
		false
	} else {
		return Err(io::Error::new(
			io::ErrorKind::InvalidData,
			"target line does not contain a markdown checkbox"
		));
	};

	let mut out = lines.join(line_ending);
	if trailing_newline {
		out.push_str(line_ending);
	}

	let pid = std::process::id();
	let nanos = SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap_or_default()
		.as_nanos();
	let file_name = path
		.file_name()
		.map_or_else(|| "reading_list.md".into(), |n| n.to_string_lossy());
	let tmp_path = path.with_file_name(format!(".{file_name}.{pid}.{nanos}.tmp"));

	if let Err(err) = fs::write(&tmp_path, out) {
		let _ = fs::remove_file(&tmp_path);
		return Err(err);
	}
	if let Err(err) = fs::rename(&tmp_path, path) {
		let _ = fs::remove_file(&tmp_path);
		return Err(err);
	}

	Ok(new_checked)
}

/// Checks if a string looks like an HTTP(S) URL.
#[must_use]
pub fn is_http_url(s: &str) -> bool {
	s.starts_with("https://") || s.starts_with("http://")
}

/// Downloads a direct PDF URL or converts a web article URL to a cached PDF file.
pub fn fetch_or_render_pdf(
	title: &str,
	url: &str,
	force_refresh: bool
) -> Result<PathBuf, String> {
	let cache_dir = default_cache_dir()
		.ok_or_else(|| "Could not determine tdf cache directory (HOME/XDG_STATE_HOME unset)".to_owned())?;
	fs::create_dir_all(&cache_dir)
		.map_err(|e| format!("Failed to create cache directory {}: {e}", cache_dir.display()))?;

	let dest = cache_path_for(&cache_dir, title, url);
	if !force_refresh && dest.is_file() {
		return Ok(dest);
	}

	let kind = classify_url(url);
	if kind == ResourceKind::Pdf {
		download_pdf_direct(url, &dest)?;
		return Ok(dest);
	}

	// First check if a non-.pdf URL actually serves a PDF or HTML, or render via headless Chrome.
	if let Some(browser) = find_headless_browser()
		&& render_url_with_chrome(&browser, url, &dest).is_ok()
	{
		return Ok(dest);
	}

	// Fallback: download via curl and convert HTML (or accept direct PDF) via MuPDF.
	download_and_convert_via_mupdf(url, &dest)?;
	Ok(dest)
}

/// Opens `url` in the system default web browser.
pub fn open_in_browser(url: &str) -> Result<(), String> {
	#[cfg(target_os = "macos")]
	let status = Command::new("open")
		.arg(url)
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::null())
		.status();

	#[cfg(all(unix, not(target_os = "macos")))]
	let status = Command::new("xdg-open")
		.arg(url)
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::null())
		.status();

	#[cfg(windows)]
	let status = Command::new("cmd")
		.args(["/C", "start", "", url])
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::null())
		.status();

	match status {
		Ok(s) if s.success() => Ok(()),
		Ok(s) => Err(format!("Browser command exited with status {s}")),
		Err(e) => Err(format!("Failed to launch browser: {e}"))
	}
}

fn download_pdf_direct(url: &str, dest: &Path) -> Result<(), String> {
	let tmp = temp_file_in(dest.parent().unwrap_or_else(|| Path::new(".")), "dl.pdf");
	let output = Command::new("curl")
		.args([
			"-fsSL",
			"--max-time",
			"45",
			"-A",
			"Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36",
			"-o"
		])
		.arg(&tmp)
		.arg(url)
		.stdin(Stdio::null())
		.output()
		.map_err(|e| format!("Failed to run curl: {e}"))?;

	if !output.status.success() {
		let _ = fs::remove_file(&tmp);
		let stderr = String::from_utf8_lossy(&output.stderr);
		return Err(format!("Download failed: {}", stderr.trim()));
	}

	let header = fs::read(&tmp)
		.map(|b| b.into_iter().take(5).collect::<Vec<_>>())
		.unwrap_or_default();
	if header.as_slice() != b"%PDF-" {
		let _ = fs::remove_file(&tmp);
		return Err("Downloaded file is not a valid PDF (site may require browser)".into());
	}

	fs::rename(&tmp, dest).map_err(|e| {
		let _ = fs::remove_file(&tmp);
		format!("Failed to store cached PDF: {e}")
	})
}

fn render_url_with_chrome(browser: &Path, url: &str, dest: &Path) -> Result<(), String> {
	let parent = dest.parent().unwrap_or_else(|| Path::new("."));
	let tmp_pdf = temp_file_in(parent, "chrome.pdf");
	let profile_dir = env::temp_dir().join(format!(
		"tdf_chrome_prof_{}_{}",
		std::process::id(),
		now_nanos()
	));
	let _ = fs::create_dir_all(&profile_dir);

	let print_arg = format!("--print-to-pdf={}", tmp_pdf.display());
	let profile_arg = format!("--user-data-dir={}", profile_dir.display());

	let status = Command::new(browser)
		.args([
			"--headless=new",
			"--disable-gpu",
			"--no-first-run",
			"--no-default-browser-check",
			"--no-pdf-header-footer",
			"--virtual-time-budget=8000",
			&profile_arg,
			&print_arg,
			url
		])
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::null())
		.status();

	let _ = fs::remove_dir_all(&profile_dir);

	match status {
		Ok(s) if s.success() && tmp_pdf.is_file() => {
			let size = fs::metadata(&tmp_pdf).map_or(0, |m| m.len());
			if size < 512 {
				let _ = fs::remove_file(&tmp_pdf);
				return Err("Chrome produced an empty PDF".into());
			}
			fs::rename(&tmp_pdf, dest).map_err(|e| {
				let _ = fs::remove_file(&tmp_pdf);
				format!("Failed to store rendered PDF: {e}")
			})
		}
		Ok(s) => {
			let _ = fs::remove_file(&tmp_pdf);
			Err(format!("Headless browser exited with {s}"))
		}
		Err(e) => {
			let _ = fs::remove_file(&tmp_pdf);
			Err(format!("Failed to run headless browser: {e}"))
		}
	}
}

fn download_and_convert_via_mupdf(url: &str, dest: &Path) -> Result<(), String> {
	let parent = dest.parent().unwrap_or_else(|| Path::new("."));
	let tmp_html = temp_file_in(parent, "page.html");

	let output = Command::new("curl")
		.args([
			"-fsSL",
			"--max-time",
			"30",
			"-A",
			"Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36",
			"-o"
		])
		.arg(&tmp_html)
		.arg(url)
		.stdin(Stdio::null())
		.output()
		.map_err(|e| format!("Failed to run curl: {e}"))?;

	if !output.status.success() {
		let _ = fs::remove_file(&tmp_html);
		let stderr = String::from_utf8_lossy(&output.stderr);
		return Err(format!("Failed to fetch URL: {}", stderr.trim()));
	}

	let raw = fs::read(&tmp_html).map_err(|e| format!("Failed to read fetched file: {e}"))?;
	if raw.starts_with(b"%PDF-") {
		return fs::rename(&tmp_html, dest).map_err(|e| {
			let _ = fs::remove_file(&tmp_html);
			format!("Failed to store PDF: {e}")
		});
	}

	#[cfg(windows)]
	let opened = mupdf::Document::open(&*tmp_html.to_string_lossy());
	#[cfg(not(windows))]
	let opened = mupdf::Document::open(tmp_html.as_path());

	let mut doc = opened.map_err(|e| {
		let _ = fs::remove_file(&tmp_html);
		format!("MuPDF could not open fetched HTML: {e}")
	})?;
	let _ = doc.layout(595.0, 842.0, 11.0);
	let page_count = doc.page_count().unwrap_or(1).max(1);
	let pdf_doc = doc.convert_to_pdf(0, page_count - 1, 0).map_err(|e| {
		let _ = fs::remove_file(&tmp_html);
		format!("MuPDF HTML-to-PDF conversion failed: {e}")
	})?;

	let tmp_pdf = temp_file_in(parent, "mupdf.pdf");
	let tmp_pdf_str = tmp_pdf
		.to_str()
		.ok_or_else(|| "Non-UTF8 temp path".to_owned())?;
	let save_res = pdf_doc.save(tmp_pdf_str);
	let _ = fs::remove_file(&tmp_html);

	save_res.map_err(|e| {
		let _ = fs::remove_file(&tmp_pdf);
		format!("Failed to save converted PDF: {e}")
	})?;

	fs::rename(&tmp_pdf, dest).map_err(|e| {
		let _ = fs::remove_file(&tmp_pdf);
		format!("Failed to store converted PDF: {e}")
	})
}

fn find_headless_browser() -> Option<PathBuf> {
	let direct_paths = [
		"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
		"/Applications/Chromium.app/Contents/MacOS/Chromium",
		"/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
		"/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"
	];
	for path in direct_paths {
		let p = PathBuf::from(path);
		if p.is_file() {
			return Some(p);
		}
	}

	if let Some(path_var) = env::var_os("PATH") {
		for name in ["google-chrome", "chromium", "chromium-browser", "brave-browser"] {
			for dir in env::split_paths(&path_var) {
				let candidate = dir.join(name);
				if candidate.is_file() {
					return Some(candidate);
				}
			}
		}
	}

	None
}

#[must_use]
pub fn classify_url(url: &str) -> ResourceKind {
	let without_query = url
		.split(['?', '#'])
		.next()
		.unwrap_or(url);
	if Path::new(without_query)
		.extension()
		.is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
	{
		return ResourceKind::Pdf;
	}

	let lower = url.to_ascii_lowercase();
	let browser_hosts = [
		"youtube.com/",
		"youtu.be/",
		"uops.info",
		"uica.uops.info",
		"claude.ai/artifact",
		"scholar.google.com"
	];
	if browser_hosts.iter().any(|h| lower.contains(h)) {
		return ResourceKind::BrowserPreferred;
	}

	ResourceKind::Article
}

#[must_use]
pub fn cache_path_for(cache_dir: &Path, title: &str, url: &str) -> PathBuf {
	let slug = slugify(title, 52);
	let hash = fnv1a_32(url.as_bytes());
	let stem = if slug.is_empty() {
		format!("article-{hash:08x}")
	} else {
		format!("{slug}-{hash:08x}")
	};
	cache_dir.join(format!("{stem}.pdf"))
}

fn parse_checkbox_prefix(trimmed: &str) -> Option<(bool, &str)> {
	if let Some(rest) = trimmed.strip_prefix("- [ ] ") {
		Some((false, rest))
	} else if let Some(rest) = trimmed
		.strip_prefix("- [x] ")
		.or_else(|| trimmed.strip_prefix("- [X] "))
	{
		Some((true, rest))
	} else {
		None
	}
}

fn extract_title_and_url(rest: &str) -> Option<(String, String)> {
	// Support Markdown inline link: `[Title](https://...)`
	if let Some((prefix_raw, after_open)) = rest.split_once('[')
		&& let Some((title_part, after_mid)) = after_open.split_once("](http")
		&& let Some((url_rest, _)) = after_mid.split_once(')')
	{
		let url = format!("http{url_rest}");
		let prefix = prefix_raw.trim();
		let title = if prefix.is_empty() {
			title_part.to_owned()
		} else {
			format!("{prefix} {title_part}")
		};
		return Some((title, url));
	}

	// Support bare URL: `Title – https://...` or `Title - https://...`
	let (before, scheme, after_scheme) = if let Some((b, a)) = rest.split_once("https://") {
		(b.trim(), "https://", a)
	} else if let Some((b, a)) = rest.split_once("http://") {
		(b.trim(), "http://", a)
	} else {
		return None;
	};

	let url_tail = after_scheme
		.split(|c: char| c.is_whitespace() || matches!(c, ')' | '>' | '"'))
		.next()
		.unwrap_or("")
		.trim_end_matches(['.', ',', ';']);
	if url_tail.is_empty() {
		return None;
	}

	Some((before.to_owned(), format!("{scheme}{url_tail}")))
}

fn clean_title(raw: &str, url: &str) -> String {
	let stripped = strip_markdown(raw);
	let trimmed = stripped
		.trim()
		.trim_end_matches(['–', '—', '-', ':', '|'])
		.trim();
	if trimmed.is_empty() {
		url.to_owned()
	} else {
		trimmed.to_owned()
	}
}

fn strip_markdown(input: &str) -> String {
	let mut out = String::with_capacity(input.len());
	for ch in input.chars() {
		if !matches!(ch, '*' | '`') {
			out.push(ch);
		}
	}
	out.trim().to_owned()
}

fn slugify(text: &str, max_len: usize) -> String {
	let mut out = String::new();
	let mut prev_dash = true;
	for ch in text.chars() {
		if out.len() >= max_len {
			break;
		}
		if ch.is_ascii_alphanumeric() {
			out.push(ch.to_ascii_lowercase());
			prev_dash = false;
		} else if !prev_dash {
			out.push('-');
			prev_dash = true;
		}
	}
	while out.ends_with('-') {
		out.pop();
	}
	out
}

fn fnv1a_32(bytes: &[u8]) -> u32 {
	let mut hash = 0x811c_9dc5u32;
	for &b in bytes {
		hash ^= u32::from(b);
		hash = hash.wrapping_mul(0x0100_0193);
	}
	hash
}

fn now_nanos() -> u128 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap_or_default()
		.as_nanos()
}

fn temp_file_in(dir: &Path, suffix: &str) -> PathBuf {
	dir.join(format!(
		".tdf_fetch_{}_{}_{suffix}",
		std::process::id(),
		now_nanos()
	))
}

#[cfg(test)]
mod tests {
	use super::*;

	const SAMPLE_MD: &str = "---
type: resources
updated: 2026-12-08
---

# Blogs, Articles & Tools

## 1. CPU Microarchitecture

### Kern-Blogs
- [ ] **Chips and Cheese** (Archiv) – https://chipsandcheese.com/archive
- [x] **Agner Fog** – https://www.agner.org/optimize/microarchitecture.pdf
  - [ ] *Talk:* **Carl Cook** – https://www.youtube.com/results?search_query=Carl+Cook
- [ ] [The Rust Performance Book](https://nnethercote.github.io/perf-book/)
";

	#[test]
	fn parses_markdown_reading_list_and_classifies_urls() {
		let items = parse_reading_list(SAMPLE_MD, None);
		assert_eq!(items.len(), 4, "should parse all 4 checkbox URL items");

		assert!(!items[0].checked, "first item should be unchecked");
		assert_eq!(items[0].kind, ResourceKind::Article, "blog should be Article");
		assert_eq!(
			items[0].section, "1. CPU Microarchitecture / Kern-Blogs",
			"should combine H2 and H3 headings"
		);
		assert_eq!(
			items[0].title, "Chips and Cheese (Archiv)",
			"should strip markdown bold and trailing dash"
		);

		assert!(items[1].checked, "second item should be checked");
		assert_eq!(items[1].kind, ResourceKind::Pdf, "pdf URL should be Pdf");

		assert_eq!(
			items[2].kind,
			ResourceKind::BrowserPreferred,
			"YouTube URL should be BrowserPreferred"
		);

		assert_eq!(
			items[3].title, "The Rust Performance Book",
			"markdown link syntax should parse title"
		);
		assert_eq!(
			items[3].url, "https://nnethercote.github.io/perf-book/",
			"markdown link syntax should parse URL"
		);
	}

	#[test]
	fn toggles_checkbox_in_markdown_preserving_format() {
		let dir = env::temp_dir().join(format!(
			"tdf_rl_test_{}_{}",
			std::process::id(),
			now_nanos()
		));
		fs::create_dir_all(&dir).expect("create temp dir");
		let file = dir.join("list.md");
		fs::write(&file, SAMPLE_MD).expect("write sample md");

		let items = load_reading_list(&file).expect("load list");
		let line_idx = items[0].line_index;

		let checked = toggle_checked(&file, line_idx).expect("toggle to checked");
		assert!(checked, "should now be checked");
		let reloaded = load_reading_list(&file).expect("reload list");
		assert!(reloaded[0].checked, "reloaded item should be checked");
		assert_eq!(reloaded.len(), 4, "all other items should remain intact");

		let unchecked = toggle_checked(&file, line_idx).expect("toggle back");
		assert!(!unchecked, "should now be unchecked again");

		let _ = fs::remove_dir_all(&dir);
	}

	#[test]
	fn add_and_archive_items_work() {
		let dir = env::temp_dir().join(format!(
			"tdf_rl_archive_{}_{}",
			std::process::id(),
			now_nanos()
		));
		fs::create_dir_all(&dir).expect("create temp dir");
		let file = dir.join("01_BLOGS_AND_ARTICLES.md");
		fs::write(&file, SAMPLE_MD).expect("write sample md");

		let added = add_item(
			&file,
			"Cache Oblivious Algorithms",
			"https://example.com/cache-oblivious",
			Some("CPU")
		)
		.expect("add_item should insert into matching CPU section");
		assert!(
			added.section.contains("CPU"),
			"added item should land under CPU section, got {}",
			added.section
		);

		// Duplicate URL should be rejected
		assert!(
			add_item(&file, "Dup", "https://example.com/cache-oblivious", None).is_err(),
			"duplicate URL should error"
		);

		// Archive all checked items (Agner Fog was already [x] in SAMPLE_MD)
		let (archived, archive_path) = archive_all_read(&file).expect("archive_all_read");
		assert_eq!(archived.len(), 1, "should archive the 1 pre-checked item");
		assert_eq!(
			archive_path.file_name().and_then(|n| n.to_str()),
			Some("01_BLOGS_AND_ARTICLES_ARCHIVE.md"),
			"archive should live alongside reading list"
		);
		let archive_contents = fs::read_to_string(&archive_path).expect("read archive");
		assert!(
			archive_contents.contains("microarchitecture.pdf"),
			"archive should contain archived URL"
		);

		let remaining = load_reading_list(&file).expect("reload remaining");
		assert!(
			!remaining
				.iter()
				.any(|i| i.url.contains("microarchitecture.pdf")),
			"archived item should be removed from active list"
		);

		let _ = fs::remove_dir_all(&dir);
	}
}
