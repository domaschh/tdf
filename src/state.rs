use core::fmt::Write as _;
use std::{
	collections::HashMap,
	env, fs, io,
	path::{Path, PathBuf},
	time::{SystemTime, UNIX_EPOCH}
};

const STATE_HEADER: &str = "# tdf state v1\n";
const DEFAULT_MAX_ENTRIES: usize = 1000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentEntry {
	pub path: PathBuf,
	pub page: usize,
	pub last_opened_ms: u128
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
	last_opened_ms: u128,
	page: usize
}

/// Persists the last viewed page per PDF document so `tdf` can resume where the user left off.
#[derive(Debug, Clone)]
pub struct StateStore {
	path: PathBuf,
	max_entries: usize
}

impl StateStore {
	/// Resolves the default state file path using XDG / platform conventions:
	/// - `$XDG_STATE_HOME/tdf/positions.tsv`
	/// - Unix fallback: `$HOME/.local/state/tdf/positions.tsv`
	/// - Windows fallback: `%LOCALAPPDATA%\tdf\positions.tsv` or `%APPDATA%\tdf\positions.tsv`
	#[must_use]
	pub fn default_location() -> Option<Self> {
		default_state_path().map(Self::new)
	}

	#[must_use]
	pub const fn new(path: PathBuf) -> Self {
		Self {
			path,
			max_entries: DEFAULT_MAX_ENTRIES
		}
	}

	#[must_use]
	pub fn path(&self) -> &Path {
		&self.path
	}

	/// Returns the saved 0-indexed page for `doc_path`, if any.
	#[must_use]
	pub fn load_page(&self, doc_path: &Path) -> Option<usize> {
		let entries = self.read_entries().ok()?;
		entries.get(doc_path).map(|entry| entry.page)
	}

	/// Returns the most recently opened document that still exists on disk, along with its
	/// saved 0-indexed page.
	#[must_use]
	pub fn last_opened(&self) -> Option<(PathBuf, usize)> {
		self.recent_entries()
			.into_iter()
			.next()
			.map(|entry| (entry.path, entry.page))
	}

	/// Returns all recently opened documents that still exist on disk, sorted from most recent
	/// to oldest.
	#[must_use]
	pub fn recent_entries(&self) -> Vec<RecentEntry> {
		let Ok(entries) = self.read_entries() else {
			return Vec::new();
		};
		let mut ordered: Vec<(PathBuf, Entry)> = entries.into_iter().collect();
		ordered.sort_by(|(path_a, entry_a), (path_b, entry_b)| {
			entry_b
				.last_opened_ms
				.cmp(&entry_a.last_opened_ms)
				.then_with(|| path_a.cmp(path_b))
		});

		ordered
			.into_iter()
			.filter(|(path, _)| path.is_file())
			.map(|(path, entry)| RecentEntry {
				path,
				page: entry.page,
				last_opened_ms: entry.last_opened_ms
			})
			.collect()
	}

	/// Records `page` (0-indexed) as the current position for `doc_path`.
	///
	/// Re-reads the existing state file before writing so concurrent `tdf` instances do not
	/// overwrite each other's saved positions, and writes atomically via a temporary file.
	pub fn save_page(&self, doc_path: &Path, page: usize) -> io::Result<()> {
		self.save_page_at(doc_path, page, now_millis())
	}

	fn save_page_at(&self, doc_path: &Path, page: usize, timestamp_ms: u128) -> io::Result<()> {
		let mut entries = match self.read_entries() {
			Ok(entries) => entries,
			Err(err) if err.kind() == io::ErrorKind::NotFound => HashMap::new(),
			Err(err) => {
				log::warn!(
					"Could not read existing state file {}: {err}",
					self.path.display()
				);
				HashMap::new()
			}
		};

		entries.insert(doc_path.to_path_buf(), Entry {
			last_opened_ms: timestamp_ms,
			page
		});

		let mut ordered: Vec<(PathBuf, Entry)> = entries.into_iter().collect();
		ordered.sort_by(|(path_a, entry_a), (path_b, entry_b)| {
			entry_b
				.last_opened_ms
				.cmp(&entry_a.last_opened_ms)
				.then_with(|| path_a.cmp(path_b))
		});
		ordered.truncate(self.max_entries);

		let mut serialized = String::from(STATE_HEADER);
		for (path, entry) in ordered {
			// Store pages 1-indexed in the file so it is intuitive if inspected by hand.
			let page_one_based = entry.page.saturating_add(1);
			let escaped_path = escape_path(&path);
			let _ = writeln!(
				serialized,
				"{}\t{page_one_based}\t{escaped_path}",
				entry.last_opened_ms
			);
		}

		if let Some(parent) = self.path.parent()
			&& !parent.as_os_str().is_empty()
		{
			fs::create_dir_all(parent)?;
		}

		let tmp_path = temp_sibling_path(&self.path);
		if let Err(err) = fs::write(&tmp_path, serialized) {
			let _ = fs::remove_file(&tmp_path);
			return Err(err);
		}

		if let Err(err) = fs::rename(&tmp_path, &self.path) {
			let _ = fs::remove_file(&tmp_path);
			return Err(err);
		}

		Ok(())
	}

	fn read_entries(&self) -> io::Result<HashMap<PathBuf, Entry>> {
		let contents = fs::read_to_string(&self.path)?;
		Ok(parse_entries(&contents))
	}
}

fn default_state_path() -> Option<PathBuf> {
	if let Some(xdg) = non_empty_env("XDG_STATE_HOME") {
		return Some(PathBuf::from(xdg).join("tdf").join("positions.tsv"));
	}

	#[cfg(unix)]
	if let Some(home) = non_empty_env("HOME") {
		return Some(
			PathBuf::from(home)
				.join(".local")
				.join("state")
				.join("tdf")
				.join("positions.tsv")
		);
	}

	#[cfg(windows)]
	if let Some(app_data) = non_empty_env("LOCALAPPDATA").or_else(|| non_empty_env("APPDATA")) {
		return Some(PathBuf::from(app_data).join("tdf").join("positions.tsv"));
	}

	None
}

fn non_empty_env(name: &str) -> Option<std::ffi::OsString> {
	env::var_os(name).filter(|val| !val.is_empty())
}

fn now_millis() -> u128 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap_or_default()
		.as_millis()
}

fn temp_sibling_path(path: &Path) -> PathBuf {
	let pid = std::process::id();
	let nanos = SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap_or_default()
		.as_nanos();
	let file_name = path
		.file_name()
		.map_or_else(|| "positions.tsv".into(), |n| n.to_string_lossy());
	path.with_file_name(format!(".{file_name}.{pid}.{nanos}.tmp"))
}

fn parse_entries(contents: &str) -> HashMap<PathBuf, Entry> {
	let mut entries = HashMap::new();

	for line in contents.lines() {
		let trimmed = line.trim();
		if trimmed.is_empty() || trimmed.starts_with('#') {
			continue;
		}

		let mut parts = line.splitn(3, '\t');
		let (Some(ts_str), Some(page_str), Some(path_str)) =
			(parts.next(), parts.next(), parts.next())
		else {
			continue;
		};

		let Ok(last_opened_ms) = ts_str.parse::<u128>() else {
			continue;
		};
		let Ok(page_one_based) = page_str.parse::<usize>() else {
			continue;
		};
		let Some(path) = unescape_path(path_str) else {
			continue;
		};

		let page = page_one_based.saturating_sub(1);
		entries
			.entry(path)
			.and_modify(|existing: &mut Entry| {
				if last_opened_ms >= existing.last_opened_ms {
					*existing = Entry {
						last_opened_ms,
						page
					};
				}
			})
			.or_insert(Entry {
				last_opened_ms,
				page
			});
	}

	entries
}

fn escape_str_into(s: &str, out: &mut String) {
	for ch in s.chars() {
		match ch {
			'\\' => out.push_str("\\\\"),
			'\t' => out.push_str("\\t"),
			'\n' => out.push_str("\\n"),
			'\r' => out.push_str("\\r"),
			_ => out.push(ch)
		}
	}
}

fn escape_path(path: &Path) -> String {
	let mut out = String::new();

	#[cfg(unix)]
	{
		use std::os::unix::ffi::OsStrExt as _;
		let mut bytes = path.as_os_str().as_bytes();
		while !bytes.is_empty() {
			match core::str::from_utf8(bytes) {
				Ok(valid) => {
					escape_str_into(valid, &mut out);
					break;
				}
				Err(err) => {
					let (valid, rest) = bytes.split_at(err.valid_up_to());
					if let Ok(valid_str) = core::str::from_utf8(valid) {
						escape_str_into(valid_str, &mut out);
					}
					let invalid_len = err.error_len().unwrap_or(rest.len());
					for &byte in &rest[..invalid_len] {
						let _ = write!(out, "\\x{byte:02x}");
					}
					bytes = &rest[invalid_len..];
				}
			}
		}
	}

	#[cfg(not(unix))]
	{
		escape_str_into(&path.to_string_lossy(), &mut out);
	}

	out
}

fn unescape_path(escaped: &str) -> Option<PathBuf> {
	let mut bytes = Vec::with_capacity(escaped.len());
	let mut raw = escaped.as_bytes().iter().copied();

	while let Some(b) = raw.next() {
		if b != b'\\' {
			bytes.push(b);
			continue;
		}

		match raw.next()? {
			b'\\' => bytes.push(b'\\'),
			b't' => bytes.push(b'\t'),
			b'n' => bytes.push(b'\n'),
			b'r' => bytes.push(b'\r'),
			b'x' => {
				let hi = hex_nibble(raw.next()?)?;
				let lo = hex_nibble(raw.next()?)?;
				bytes.push((hi << 4) | lo);
			}
			_ => return None
		}
	}

	#[cfg(unix)]
	{
		use std::{ffi::OsString, os::unix::ffi::OsStringExt as _};
		Some(PathBuf::from(OsString::from_vec(bytes)))
	}

	#[cfg(not(unix))]
	{
		String::from_utf8(bytes).ok().map(PathBuf::from)
	}
}

const fn hex_nibble(byte: u8) -> Option<u8> {
	match byte {
		b'0'..=b'9' => Some(byte - b'0'),
		b'a'..=b'f' => Some(byte - b'a' + 10),
		b'A'..=b'F' => Some(byte - b'A' + 10),
		_ => None
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn unique_test_dir(name: &str) -> PathBuf {
		let pid = std::process::id();
		let nanos = SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.unwrap_or_default()
			.as_nanos();
		let dir = env::temp_dir().join(format!("tdf_state_test_{name}_{pid}_{nanos}"));
		fs::create_dir_all(&dir).expect("should create temp test dir");
		dir
	}

	#[test]
	fn save_and_load_roundtrip() {
		let dir = unique_test_dir("roundtrip");
		let store = StateStore::new(dir.join("positions.tsv"));
		let doc_a = Path::new("/tmp/book_a.pdf");
		let doc_b = Path::new("/tmp/book_b.pdf");

		assert_eq!(
			store.load_page(doc_a),
			None,
			"missing state file should yield None"
		);

		store
			.save_page_at(doc_a, 14, 1000)
			.expect("saving doc_a should succeed");
		store
			.save_page_at(doc_b, 3, 2000)
			.expect("saving doc_b should succeed");

		assert_eq!(store.load_page(doc_a), Some(14), "doc_a page should match");
		assert_eq!(store.load_page(doc_b), Some(3), "doc_b page should match");

		// Updating doc_a should keep doc_b intact
		store
			.save_page_at(doc_a, 42, 3000)
			.expect("updating doc_a should succeed");
		assert_eq!(
			store.load_page(doc_a),
			Some(42),
			"doc_a page should be updated"
		);
		assert_eq!(
			store.load_page(doc_b),
			Some(3),
			"doc_b page should be preserved"
		);

		let _ = fs::remove_dir_all(&dir);
	}

	#[test]
	fn last_opened_returns_newest_existing_file() {
		let dir = unique_test_dir("last_opened");
		let store = StateStore::new(dir.join("positions.tsv"));

		let doc_old = dir.join("old.pdf");
		let doc_mid = dir.join("mid.pdf");
		let doc_missing = dir.join("deleted.pdf");
		fs::write(&doc_old, b"%PDF").expect("should create old.pdf");
		fs::write(&doc_mid, b"%PDF").expect("should create mid.pdf");

		store
			.save_page_at(&doc_old, 2, 1000)
			.expect("saving old should succeed");
		store
			.save_page_at(&doc_mid, 9, 2000)
			.expect("saving mid should succeed");
		store
			.save_page_at(&doc_missing, 15, 3000)
			.expect("saving missing should succeed");

		assert_eq!(
			store.last_opened(),
			Some((doc_mid, 9)),
			"last_opened should skip non-existent files and pick the newest existing file"
		);

		let _ = fs::remove_dir_all(&dir);
	}

	#[test]
	fn special_characters_in_paths_roundtrip() {
		let dir = unique_test_dir("special_chars");
		let store = StateStore::new(dir.join("positions.tsv"));

		let tricky = Path::new("/tmp/my\tdir\\with\nnewline\rand unicode 日本語.pdf");
		store
			.save_page_at(tricky, 7, 1000)
			.expect("saving tricky path should succeed");

		assert_eq!(
			store.load_page(tricky),
			Some(7),
			"escaped path should roundtrip cleanly"
		);

		#[cfg(unix)]
		{
			use std::{ffi::OsStr, os::unix::ffi::OsStrExt as _};
			let non_utf8 = Path::new(OsStr::from_bytes(b"/tmp/raw_\xff_\xfe_file.pdf"));
			store
				.save_page_at(non_utf8, 19, 2000)
				.expect("saving non-utf8 path should succeed");
			assert_eq!(
				store.load_page(non_utf8),
				Some(19),
				"non-utf8 unix path should roundtrip losslessly"
			);
		}

		let _ = fs::remove_dir_all(&dir);
	}

	#[test]
	fn ignores_malformed_lines() {
		let parsed = parse_entries(
			"# comment\n\nnot_enough_cols\nbad_ts\t5\t/a.pdf\n100\tbad_page\t/b.pdf\n200\t0\t/zero.pdf\n300\t12\t/ok.pdf\n"
		);

		assert_eq!(parsed.len(), 2, "only valid lines should be parsed");
		assert_eq!(
			parsed.get(Path::new("/zero.pdf")).map(|e| e.page),
			Some(0),
			"0 in file should saturate to page 0"
		);
		assert_eq!(
			parsed.get(Path::new("/ok.pdf")).map(|e| e.page),
			Some(11),
			"1-based 12 should map to 0-based 11"
		);
	}

	#[test]
	fn prunes_oldest_entries_above_limit() {
		let dir = unique_test_dir("prune");
		let store = StateStore {
			path: dir.join("positions.tsv"),
			max_entries: 2
		};

		let p1 = Path::new("/tmp/1.pdf");
		let p2 = Path::new("/tmp/2.pdf");
		let p3 = Path::new("/tmp/3.pdf");

		store.save_page_at(p1, 1, 100).expect("save p1");
		store.save_page_at(p2, 2, 200).expect("save p2");
		store.save_page_at(p3, 3, 300).expect("save p3");

		assert_eq!(
			store.load_page(p1),
			None,
			"oldest entry should have been pruned"
		);
		assert_eq!(store.load_page(p2), Some(2), "p2 should remain");
		assert_eq!(store.load_page(p3), Some(3), "p3 should remain");

		let _ = fs::remove_dir_all(&dir);
	}
}
