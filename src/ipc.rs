use std::{
	env, fs, io,
	path::{Path, PathBuf},
	sync::{Arc, RwLock},
	time::{Duration, SystemTime, UNIX_EPOCH}
};

use flume::Sender;

use crate::{json::{self, JsonValue}, renderer::TocEntry};

/// Live viewer state shared between the TUI event loop and the IPC socket listener.
#[derive(Debug, Clone)]
pub struct LiveViewerState {
	pub pid: u32,
	pub file_path: PathBuf,
	pub file_name: String,
	pub current_page: usize,
	pub pages_shown: usize,
	pub total_pages: usize,
	pub last_active_ms: u128,
	pub search_term: Option<String>,
	pub toc: Vec<TocEntry>
}

impl LiveViewerState {
	#[must_use]
	pub fn new(file_path: PathBuf, file_name: String, initial_page: usize) -> Self {
		Self {
			pid: std::process::id(),
			file_path,
			file_name,
			current_page: initial_page,
			pages_shown: 1,
			total_pages: 0,
			last_active_ms: now_millis(),
			search_term: None,
			toc: Vec::new()
		}
	}

	pub fn touch(&mut self) {
		self.last_active_ms = now_millis();
	}

	#[must_use]
	pub fn visible_pages_1based(&self) -> Vec<usize> {
		let count = self.pages_shown.max(1);
		let start = self.current_page + 1;
		let end = if self.total_pages > 0 {
			(self.current_page + count).min(self.total_pages)
		} else {
			start
		};
		(start..=end).collect()
	}

	#[must_use]
	pub fn current_section(&self) -> Option<String> {
		self.toc
			.iter()
			.rev()
			.find(|entry| entry.page <= self.current_page)
			.map(|entry| entry.title.clone())
	}

	#[must_use]
	pub fn to_status_json(&self) -> JsonValue {
		let visible = self
			.visible_pages_1based()
			.into_iter()
			.map(JsonValue::from)
			.collect();
		JsonValue::object(vec![
			("ok", true.into()),
			("pid", self.pid.into()),
			("file_path", self.file_path.to_string_lossy().into_owned().into()),
			("file_name", self.file_name.clone().into()),
			("current_page", (self.current_page + 1).into()),
			("visible_pages", JsonValue::Array(visible)),
			("total_pages", self.total_pages.into()),
			(
				"current_section",
				self.current_section()
					.map_or(JsonValue::Null, JsonValue::String)
			),
			(
				"search_term",
				self.search_term
					.clone()
					.map_or(JsonValue::Null, JsonValue::String)
			),
			("last_active_ms", self.last_active_ms.into())
		])
	}
}

/// Commands sent from external agents/CLI over IPC into the live `tdf` event loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteCommand {
	JumpToPage(usize),
	Search(String)
}

/// Snapshot of a running `tdf` instance returned by client queries.
#[derive(Debug, Clone)]
pub struct InstanceStatus {
	pub pid: u32,
	pub socket_path: PathBuf,
	pub file_path: PathBuf,
	pub file_name: String,
	pub current_page: usize,
	pub visible_pages: Vec<usize>,
	pub total_pages: usize,
	pub current_section: Option<String>,
	pub search_term: Option<String>,
	pub last_active_ms: u128
}

impl InstanceStatus {
	#[must_use]
	pub fn to_json(&self) -> JsonValue {
		JsonValue::object(vec![
			("pid", self.pid.into()),
			("file_path", self.file_path.to_string_lossy().into_owned().into()),
			("file_name", self.file_name.clone().into()),
			("current_page", self.current_page.into()),
			(
				"visible_pages",
				JsonValue::Array(
					self.visible_pages
						.iter()
						.copied()
						.map(JsonValue::from)
						.collect()
				)
			),
			("total_pages", self.total_pages.into()),
			(
				"current_section",
				self.current_section
					.clone()
					.map_or(JsonValue::Null, JsonValue::String)
			),
			(
				"search_term",
				self.search_term
					.clone()
					.map_or(JsonValue::Null, JsonValue::String)
			),
			("last_active_ms", self.last_active_ms.into())
		])
	}
}

#[must_use]
pub fn default_instances_dir() -> Option<PathBuf> {
	if let Some(xdg) = env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
		return Some(PathBuf::from(xdg).join("tdf").join("instances"));
	}

	#[cfg(unix)]
	if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
		return Some(
			PathBuf::from(home)
				.join(".local")
				.join("state")
				.join("tdf")
				.join("instances")
		);
	}

	None
}

fn now_millis() -> u128 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap_or_default()
		.as_millis()
}

/// Guard that keeps the IPC Unix socket alive and unlinks it when `tdf` exits.
pub struct IpcServerHandle {
	socket_path: PathBuf
}

impl IpcServerHandle {
	#[must_use]
	pub fn socket_path(&self) -> &Path {
		&self.socket_path
	}
}

impl Drop for IpcServerHandle {
	fn drop(&mut self) {
		let _ = fs::remove_file(&self.socket_path);
	}
}

/// Starts the IPC Unix domain socket server in the default runtime directory.
pub fn start_default_server(
	state: Arc<RwLock<LiveViewerState>>,
	cmd_tx: Sender<RemoteCommand>
) -> Option<IpcServerHandle> {
	let dir = default_instances_dir()?;
	match start_server_in_dir(&dir, state, cmd_tx) {
		Ok(handle) => Some(handle),
		Err(e) => {
			log::warn!("Couldn't start tdf IPC socket in {}: {e}", dir.display());
			None
		}
	}
}

/// Starts an IPC server in `dir` listening on `tdf-<pid>.sock`.
#[cfg(unix)]
pub fn start_server_in_dir(
	dir: &Path,
	state: Arc<RwLock<LiveViewerState>>,
	cmd_tx: Sender<RemoteCommand>
) -> io::Result<IpcServerHandle> {
	use std::os::unix::net::UnixListener;

	fs::create_dir_all(dir)?;
	let socket_path = dir.join(format!("tdf-{}.sock", std::process::id()));
	if socket_path.exists() {
		let _ = fs::remove_file(&socket_path);
	}

	let listener = UnixListener::bind(&socket_path)?;

	std::thread::Builder::new()
		.name("tdf-ipc".into())
		.spawn(move || {
			for incoming in listener.incoming() {
				let Ok(stream) = incoming else {
					continue;
				};
				handle_unix_client(stream, &state, &cmd_tx);
			}
		})?;

	Ok(IpcServerHandle { socket_path })
}

#[cfg(not(unix))]
pub fn start_server_in_dir(
	_dir: &Path,
	_state: Arc<RwLock<LiveViewerState>>,
	_cmd_tx: Sender<RemoteCommand>
) -> io::Result<IpcServerHandle> {
	Err(io::Error::new(
		io::ErrorKind::Unsupported,
		"IPC sockets are only supported on Unix"
	))
}

#[cfg(unix)]
fn handle_unix_client(
	mut stream: std::os::unix::net::UnixStream,
	state: &Arc<RwLock<LiveViewerState>>,
	cmd_tx: &Sender<RemoteCommand>
) {
	use std::io::{BufRead as _, BufReader, Write as _};

	let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
	let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));

	let mut line = String::new();
	{
		let mut reader = BufReader::new(&stream);
		if reader.read_line(&mut line).is_err() {
			return;
		}
	}

	let response = dispatch_ipc_request(line.trim(), state, cmd_tx);
	let mut payload = response.to_json_string();
	payload.push('\n');
	let _ = stream.write_all(payload.as_bytes());
	let _ = stream.flush();
}

fn dispatch_ipc_request(
	raw_json: &str,
	state: &Arc<RwLock<LiveViewerState>>,
	cmd_tx: &Sender<RemoteCommand>
) -> JsonValue {
	let Ok(req) = json::parse(raw_json) else {
		return err_json("Invalid JSON request");
	};
	let Some(cmd) = req.get("cmd").and_then(JsonValue::as_str) else {
		return err_json("Missing 'cmd' field");
	};

	match cmd {
		"status" => {
			let Ok(guard) = state.read() else {
				return err_json("Viewer state lock poisoned");
			};
			guard.to_status_json()
		}
		"goto" => {
			let Some(page_1based) = req.get("page").and_then(JsonValue::as_usize) else {
				return err_json("Missing or invalid 1-based 'page' integer");
			};
			if page_1based == 0 {
				return err_json("Page number must be >= 1");
			}
			let total = state.read().map_or(0, |g| g.total_pages);
			let target_0based = if total > 0 {
				(page_1based - 1).min(total - 1)
			} else {
				page_1based - 1
			};
			if let Err(e) = cmd_tx.send(RemoteCommand::JumpToPage(target_0based)) {
				return err_json(&format!("Failed to notify tdf viewer: {e}"));
			}
			JsonValue::object(vec![
				("ok", true.into()),
				("page", (target_0based + 1).into())
			])
		}
		"search" => {
			let query = req
				.get("query")
				.and_then(JsonValue::as_str)
				.unwrap_or("")
				.to_owned();
			if let Err(e) = cmd_tx.send(RemoteCommand::Search(query.clone())) {
				return err_json(&format!("Failed to notify tdf viewer: {e}"));
			}
			JsonValue::object(vec![("ok", true.into()), ("query", query.into())])
		}
		other => err_json(&format!("Unknown IPC command '{other}'"))
	}
}

fn err_json(msg: &str) -> JsonValue {
	JsonValue::object(vec![("ok", false.into()), ("error", msg.into())])
}

/// Lists all currently active `tdf` instances in the default instances directory, sorted by most
/// recently active first. Stale sockets from dead processes are cleaned up automatically.
#[must_use]
pub fn list_instances() -> Vec<InstanceStatus> {
	let Some(dir) = default_instances_dir() else {
		return Vec::new();
	};
	list_instances_in_dir(&dir)
}

#[cfg(unix)]
#[must_use]
pub fn list_instances_in_dir(dir: &Path) -> Vec<InstanceStatus> {
	let Ok(entries) = fs::read_dir(dir) else {
		return Vec::new();
	};

	let mut live = Vec::new();
	for entry in entries.flatten() {
		let path = entry.path();
		let is_sock_name = path
			.file_name()
			.and_then(|n| n.to_str())
			.is_some_and(|n| n.starts_with("tdf-"))
			&& path
				.extension()
				.is_some_and(|ext| ext.eq_ignore_ascii_case("sock"));
		if !is_sock_name {
			continue;
		}

		match send_request_to_socket(&path, &JsonValue::object(vec![("cmd", "status".into())])) {
			Ok(resp) => {
				if let Some(status) = parse_status_response(&path, &resp) {
					live.push(status);
				}
			}
			Err(e)
				if matches!(
					e.kind(),
					io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
				) =>
			{
				let _ = fs::remove_file(&path);
			}
			Err(_) => ()
		}
	}

	live.sort_by(|a, b| {
		b.last_active_ms
			.cmp(&a.last_active_ms)
			.then_with(|| a.pid.cmp(&b.pid))
	});
	live
}

#[cfg(not(unix))]
#[must_use]
pub fn list_instances_in_dir(_dir: &Path) -> Vec<InstanceStatus> {
	Vec::new()
}

/// Resolves a target running `tdf` instance: either by explicit `pid`, or the most recently active
/// instance if `pid` is `None`.
pub fn resolve_instance(pid: Option<u32>) -> Result<InstanceStatus, String> {
	let instances = list_instances();
	if let Some(target_pid) = pid {
		instances
			.into_iter()
			.find(|inst| inst.pid == target_pid)
			.ok_or_else(|| format!("No running tdf instance found with PID {target_pid}"))
	} else {
		instances.into_iter().next().ok_or_else(|| {
			"No running tdf instance found. Open a PDF with `tdf <file.pdf>` first.".into()
		})
	}
}

pub fn send_goto(socket_path: &Path, page_1based: usize) -> Result<usize, String> {
	let req = JsonValue::object(vec![("cmd", "goto".into()), ("page", page_1based.into())]);
	let resp = send_request_to_socket(socket_path, &req)
		.map_err(|e| format!("Failed to communicate with tdf: {e}"))?;
	if resp.get("ok").and_then(JsonValue::as_bool) != Some(true) {
		let err = resp
			.get("error")
			.and_then(JsonValue::as_str)
			.unwrap_or("Unknown error");
		return Err(err.to_owned());
	}
	Ok(resp
		.get("page")
		.and_then(JsonValue::as_usize)
		.unwrap_or(page_1based))
}

pub fn send_search(socket_path: &Path, query: &str) -> Result<(), String> {
	let req = JsonValue::object(vec![("cmd", "search".into()), ("query", query.into())]);
	let resp = send_request_to_socket(socket_path, &req)
		.map_err(|e| format!("Failed to communicate with tdf: {e}"))?;
	if resp.get("ok").and_then(JsonValue::as_bool) != Some(true) {
		let err = resp
			.get("error")
			.and_then(JsonValue::as_str)
			.unwrap_or("Unknown error");
		return Err(err.to_owned());
	}
	Ok(())
}

#[cfg(unix)]
fn send_request_to_socket(socket_path: &Path, req: &JsonValue) -> io::Result<JsonValue> {
	use std::{
		io::{BufRead as _, BufReader, Write as _},
		os::unix::net::UnixStream
	};

	let mut stream = UnixStream::connect(socket_path)?;
	stream.set_read_timeout(Some(Duration::from_millis(500)))?;
	stream.set_write_timeout(Some(Duration::from_millis(500)))?;

	let mut payload = req.to_json_string();
	payload.push('\n');
	stream.write_all(payload.as_bytes())?;
	stream.flush()?;

	let mut line = String::new();
	let mut reader = BufReader::new(&stream);
	reader.read_line(&mut line)?;

	json::parse(line.trim()).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[cfg(not(unix))]
fn send_request_to_socket(_socket_path: &Path, _req: &JsonValue) -> io::Result<JsonValue> {
	Err(io::Error::new(
		io::ErrorKind::Unsupported,
		"IPC sockets are only supported on Unix"
	))
}

fn parse_status_response(socket_path: &Path, resp: &JsonValue) -> Option<InstanceStatus> {
	if resp.get("ok").and_then(JsonValue::as_bool) != Some(true) {
		return None;
	}
	let pid = u32::try_from(resp.get("pid").and_then(JsonValue::as_u64)?).ok()?;
	let file_path = PathBuf::from(resp.get("file_path").and_then(JsonValue::as_str)?);
	let file_name = resp
		.get("file_name")
		.and_then(JsonValue::as_str)?
		.to_owned();
	let current_page = resp.get("current_page").and_then(JsonValue::as_usize)?;
	let total_pages = resp.get("total_pages").and_then(JsonValue::as_usize)?;
	let visible_pages = resp
		.get("visible_pages")
		.and_then(JsonValue::as_array)
		.map(|arr| {
			arr.iter()
				.filter_map(JsonValue::as_usize)
				.collect::<Vec<_>>()
		})
		.filter(|v| !v.is_empty())
		.unwrap_or_else(|| vec![current_page]);
	let current_section = resp
		.get("current_section")
		.and_then(JsonValue::as_str)
		.map(str::to_owned);
	let search_term = resp
		.get("search_term")
		.and_then(JsonValue::as_str)
		.map(str::to_owned);
	let last_active_ms = u128::from(
		resp.get("last_active_ms")
			.and_then(JsonValue::as_u64)
			.unwrap_or(0)
	);

	Some(InstanceStatus {
		pid,
		socket_path: socket_path.to_path_buf(),
		file_path,
		file_name,
		current_page,
		visible_pages,
		total_pages,
		current_section,
		search_term,
		last_active_ms
	})
}

#[cfg(test)]
mod tests {
	#[cfg(unix)]
	use super::*;

	#[cfg(unix)]
	#[test]
	fn ipc_server_and_client_roundtrip() {
		let dir = env::temp_dir().join(format!(
			"tdf_ipc_test_{}_{}",
			std::process::id(),
			now_millis()
		));
		let mut initial = LiveViewerState::new(
			PathBuf::from("/tmp/memory.pdf"),
			"memory.pdf".into(),
			16
		);
		initial.pages_shown = 2;
		initial.total_pages = 114;
		initial.toc.push(TocEntry {
			title: "3.3 CPU Caches".into(),
			page: 14,
			depth: 1
		});

		let state = Arc::new(RwLock::new(initial));
		let (tx, rx) = flume::unbounded();

		let handle = start_server_in_dir(&dir, state, tx).expect("IPC server should start");
		let sock = handle.socket_path().to_path_buf();

		let instances = list_instances_in_dir(&dir);
		assert_eq!(instances.len(), 1, "should discover the running test instance");
		assert_eq!(
			instances[0].visible_pages,
			vec![17, 18],
			"should report 1-based side-by-side visible pages"
		);
		assert_eq!(
			instances[0].current_section.as_deref(),
			Some("3.3 CPU Caches"),
			"should report active TOC section"
		);

		let jumped = send_goto(&sock, 42).expect("goto should succeed");
		assert_eq!(jumped, 42, "goto should confirm 1-based target page");
		assert_eq!(
			rx.recv_timeout(Duration::from_secs(1)).expect("should receive goto"),
			RemoteCommand::JumpToPage(41),
			"event loop should receive 0-based page 41"
		);

		send_search(&sock, "associativity").expect("search should succeed");
		assert_eq!(
			rx.recv_timeout(Duration::from_secs(1)).expect("should receive search"),
			RemoteCommand::Search("associativity".into()),
			"event loop should receive search query"
		);

		drop(handle);
		assert!(!sock.exists(), "socket file should be removed on drop");
		let _ = fs::remove_dir_all(&dir);
	}
}
