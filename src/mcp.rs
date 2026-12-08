use core::fmt::Write as _;
use std::{
	env, fs,
	io::{self, BufRead as _, Write as _}
};

use crate::{
	ipc,
	json::{self, JsonValue},
	pdf_query
};

const SUPPORTED_PROTOCOL_VERSION: &str = "2024-11-05";

/// Runs the MCP (Model Context Protocol) JSON-RPC 2.0 stdio server loop until stdin EOF.
pub fn run_stdio_server() -> io::Result<()> {
	let stdin = io::stdin();
	let stdout = io::stdout();
	let mut line = String::new();

	loop {
		line.clear();
		let n = stdin.lock().read_line(&mut line)?;
		if n == 0 {
			break;
		}
		let trimmed = line.trim();
		if trimmed.is_empty() {
			continue;
		}

		if let Some(response) = handle_jsonrpc_message(trimmed) {
			let mut out = response.to_json_string();
			out.push('\n');
			let mut writer = stdout.lock();
			writer.write_all(out.as_bytes())?;
			writer.flush()?;
		}
	}

	Ok(())
}

/// Processes a single JSON-RPC 2.0 message line and returns an optional response value
/// (`None` for notifications that carry no `id`).
#[must_use]
pub fn handle_jsonrpc_message(raw: &str) -> Option<JsonValue> {
	let req = match json::parse(raw) {
		Ok(val) => val,
		Err(err) => {
			return Some(jsonrpc_error(
				JsonValue::Null,
				-32700,
				&format!("Parse error: {err}")
			));
		}
	};

	let id = req.get("id").cloned();
	let Some(method) = req.get("method").and_then(JsonValue::as_str) else {
		return id.map(|req_id| jsonrpc_error(req_id, -32600, "Invalid Request: missing 'method'"));
	};

	// Notifications (no `id`) must not receive a response per JSON-RPC 2.0.
	let req_id = id?;

	let params = req.get("params");

	match method {
		"initialize" => {
			let client_ver = params
				.and_then(|p| p.get("protocolVersion"))
				.and_then(JsonValue::as_str)
				.unwrap_or(SUPPORTED_PROTOCOL_VERSION);

			Some(jsonrpc_result(
				req_id,
				JsonValue::object(vec![
					("protocolVersion", client_ver.into()),
					(
						"capabilities",
						JsonValue::object(vec![("tools", JsonValue::object(vec![]))])
					),
					(
						"serverInfo",
						JsonValue::object(vec![
							("name", "tdf".into()),
							("version", env!("CARGO_PKG_VERSION").into())
						])
					),
					(
						"instructions",
						"Inspect and navigate the user's live `tdf` terminal PDF viewer. Call `get_current_view` to read what the user is currently looking at, `render_page` to visually inspect diagrams/figures/equations, `search_pdf` to fuzzy-search the document, and `jump_to_page` or `highlight_search` to navigate the viewer.".into()
					)
				])
			))
		}
		"ping" => Some(jsonrpc_result(req_id, JsonValue::object(vec![]))),
		"tools/list" => Some(jsonrpc_result(
			req_id,
			JsonValue::object(vec![("tools", tool_definitions())])
		)),
		"tools/call" => {
			let Some(tool_name) = params
				.and_then(|p| p.get("name"))
				.and_then(JsonValue::as_str)
			else {
				return Some(jsonrpc_error(req_id, -32602, "Missing tool 'name'"));
			};
			let args = params.and_then(|p| p.get("arguments"));
			let tool_result = dispatch_tool(tool_name, args);
			Some(jsonrpc_result(req_id, tool_result))
		}
		other => Some(jsonrpc_error(
			req_id,
			-32601,
			&format!("Method not found: {other}")
		))
	}
}

fn jsonrpc_result(id: JsonValue, result: JsonValue) -> JsonValue {
	JsonValue::object(vec![
		("jsonrpc", "2.0".into()),
		("id", id),
		("result", result)
	])
}

fn jsonrpc_error(id: JsonValue, code: i64, message: &str) -> JsonValue {
	JsonValue::object(vec![
		("jsonrpc", "2.0".into()),
		("id", id),
		(
			"error",
			JsonValue::object(vec![("code", code.into()), ("message", message.into())])
		)
	])
}

fn tool_text_ok(text: String) -> JsonValue {
	JsonValue::object(vec![
		(
			"content",
			JsonValue::Array(vec![JsonValue::object(vec![
				("type", "text".into()),
				("text", text.into())
			])])
		),
		("isError", false.into())
	])
}

fn tool_error(msg: &str) -> JsonValue {
	JsonValue::object(vec![
		(
			"content",
			JsonValue::Array(vec![JsonValue::object(vec![
				("type", "text".into()),
				("text", msg.into())
			])])
		),
		("isError", true.into())
	])
}

fn dispatch_tool(name: &str, args: Option<&JsonValue>) -> JsonValue {
	let pid = args
		.and_then(|a| a.get("pid"))
		.and_then(JsonValue::as_u64)
		.and_then(|v| u32::try_from(v).ok());

	match name {
		"list_open_pdfs" => {
			let instances = ipc::list_instances();
			if instances.is_empty() {
				return tool_text_ok("No running tdf PDF viewer instances found.".into());
			}
			let json_list = JsonValue::Array(
				instances
					.iter()
					.map(ipc::InstanceStatus::to_json)
					.collect()
			);
			tool_text_ok(json_list.to_json_string())
		}
		"get_current_view" => {
			let inst = match ipc::resolve_instance(pid) {
				Ok(i) => i,
				Err(e) => return tool_error(&e)
			};

			let include_surrounding = args
				.and_then(|a| a.get("include_surrounding"))
				.and_then(JsonValue::as_bool)
				.unwrap_or(false);

			let mut pages = inst.visible_pages.clone();
			if include_surrounding && inst.total_pages > 0 {
				if let Some(&first) = pages.first()
					&& first > 1
				{
					pages.insert(0, first - 1);
				}
				if let Some(&last) = pages.last()
					&& last < inst.total_pages
				{
					pages.push(last + 1);
				}
			}

			let extracted = match pdf_query::extract_pages_text(&inst.file_path, &pages) {
				Ok(t) => t,
				Err(e) => return tool_error(&e)
			};

			let mut out = String::new();
			let _ = writeln!(out, "File: {} ({})", inst.file_name, inst.file_path.display());
			let _ = writeln!(out, "PID: {}", inst.pid);
			let _ = writeln!(
				out,
				"Visible page(s): {:?} / {}",
				inst.visible_pages, inst.total_pages
			);
			if let Some(ref sec) = inst.current_section {
				let _ = writeln!(out, "Current section: {sec}");
			}
			if let Some(ref term) = inst.search_term {
				let _ = writeln!(out, "Active search: {term}");
			}
			for (page_num, text) in extracted {
				let _ = writeln!(out, "\n--- Page {page_num} ---\n{}", text.trim());
			}
			tool_text_ok(out)
		}
		"render_page" => {
			let inst = match ipc::resolve_instance(pid) {
				Ok(i) => i,
				Err(e) => return tool_error(&e)
			};

			let dpi = args
				.and_then(|a| a.get("dpi"))
				.and_then(JsonValue::as_f64)
				.map_or(144.0, |v| v as f32);

			let target_pages = match args.and_then(|a| a.get("page")).and_then(JsonValue::as_usize)
			{
				Some(p) => vec![p],
				None => inst.visible_pages.clone()
			};

			let mut content = Vec::new();
			let mut summary = format!(
				"Rendered {} page(s) from {} ({}):",
				target_pages.len(),
				inst.file_name,
				inst.file_path.display()
			);

			for page_num in target_pages {
				let png = match pdf_query::render_page_to_png(&inst.file_path, page_num, dpi) {
					Ok(bytes) => bytes,
					Err(e) => return tool_error(&e)
				};

				let tmp_path = env::temp_dir().join(format!(
					"tdf_mcp_{}_p{page_num}.png",
					inst.pid
				));
				let _ = fs::write(&tmp_path, &png);
				let _ = write!(summary, "\n- Page {page_num}: {}", tmp_path.display());

				content.push(JsonValue::object(vec![
					("type", "image".into()),
					("data", pdf_query::base64_encode(&png).into()),
					("mimeType", "image/png".into())
				]));
			}

			content.insert(
				0,
				JsonValue::object(vec![("type", "text".into()), ("text", summary.into())])
			);

			JsonValue::object(vec![
				("content", JsonValue::Array(content)),
				("isError", false.into())
			])
		}
		"get_pages" => {
			let inst = match ipc::resolve_instance(pid) {
				Ok(i) => i,
				Err(e) => return tool_error(&e)
			};
			let Some(start) = args
				.and_then(|a| a.get("start_page"))
				.and_then(JsonValue::as_usize)
			else {
				return tool_error("Missing required 1-based 'start_page' parameter");
			};
			let end = args
				.and_then(|a| a.get("end_page"))
				.and_then(JsonValue::as_usize)
				.unwrap_or(start);
			if start == 0 || end < start {
				return tool_error("Invalid page range: start_page must be >= 1 and <= end_page");
			}
			if end - start >= 25 {
				return tool_error("Requested range too large (max 25 pages per call)");
			}

			let pages: Vec<usize> = (start..=end).collect();
			let extracted = match pdf_query::extract_pages_text(&inst.file_path, &pages) {
				Ok(t) => t,
				Err(e) => return tool_error(&e)
			};

			let mut out = format!("File: {}\n", inst.file_name);
			for (page_num, text) in extracted {
				let _ = writeln!(out, "\n--- Page {page_num} ---\n{}", text.trim());
			}
			tool_text_ok(out)
		}
		"get_toc" => {
			let inst = match ipc::resolve_instance(pid) {
				Ok(i) => i,
				Err(e) => return tool_error(&e)
			};
			let (n_pages, toc) = match pdf_query::extract_toc_from_file(&inst.file_path) {
				Ok(res) => res,
				Err(e) => return tool_error(&e)
			};

			if toc.is_empty() {
				return tool_text_ok(format!(
					"{} ({n_pages} pages) has no embedded Table of Contents / outline.",
					inst.file_name
				));
			}

			let mut out = format!("Table of Contents for {} ({n_pages} pages):\n", inst.file_name);
			for entry in toc {
				let indent = "  ".repeat(entry.depth);
				let _ = writeln!(out, "{indent}- {} (p. {})", entry.title, entry.page + 1);
			}
			tool_text_ok(out)
		}
		"search_pdf" => {
			let inst = match ipc::resolve_instance(pid) {
				Ok(i) => i,
				Err(e) => return tool_error(&e)
			};
			let Some(query) = args
				.and_then(|a| a.get("query"))
				.and_then(JsonValue::as_str)
				.map(str::trim)
				.filter(|q| !q.is_empty())
			else {
				return tool_error("Missing required non-empty 'query' parameter");
			};
			let max_results = args
				.and_then(|a| a.get("max_results"))
				.and_then(JsonValue::as_usize)
				.unwrap_or(25)
				.clamp(1, 100);

			let hits = match pdf_query::fuzzy_search_pdf(&inst.file_path, query, max_results) {
				Ok(h) => h,
				Err(e) => return tool_error(&e)
			};

			if hits.is_empty() {
				return tool_text_ok(format!("No fuzzy matches for '{query}' in {}.", inst.file_name));
			}

			let mut out = format!(
				"Top {} fuzzy match(es) for '{query}' in {}:\n",
				hits.len(),
				inst.file_name
			);
			for hit in hits {
				let _ = writeln!(out, "- p. {}: {}", hit.page, hit.line);
			}
			tool_text_ok(out)
		}
		"jump_to_page" => {
			let inst = match ipc::resolve_instance(pid) {
				Ok(i) => i,
				Err(e) => return tool_error(&e)
			};
			let Some(page) = args
				.and_then(|a| a.get("page"))
				.and_then(JsonValue::as_usize)
			else {
				return tool_error("Missing required 1-based 'page' parameter");
			};
			let landed = match ipc::send_goto(&inst.socket_path, page) {
				Ok(p) => p,
				Err(e) => return tool_error(&e)
			};
			if let Some(query) = args
				.and_then(|a| a.get("highlight"))
				.and_then(JsonValue::as_str)
				.filter(|q| !q.trim().is_empty())
				&& let Err(e) = ipc::send_search(&inst.socket_path, query)
			{
				return tool_error(&format!("Jumped to page {landed}, but search failed: {e}"));
			}
			tool_text_ok(format!("Jumped {} (PID {}) to page {landed}.", inst.file_name, inst.pid))
		}
		"highlight_search" => {
			let inst = match ipc::resolve_instance(pid) {
				Ok(i) => i,
				Err(e) => return tool_error(&e)
			};
			let query = args
				.and_then(|a| a.get("query"))
				.and_then(JsonValue::as_str)
				.unwrap_or("");
			if let Err(e) = ipc::send_search(&inst.socket_path, query) {
				return tool_error(&e);
			}
			if query.is_empty() {
				tool_text_ok(format!("Cleared search highlights in {}.", inst.file_name))
			} else {
				tool_text_ok(format!(
					"Highlighted fuzzy matches for '{query}' in {}.",
					inst.file_name
				))
			}
		}
		unknown => tool_error(&format!("Unknown tool '{unknown}'"))
	}
}

fn schema_prop(ty: &str, desc: &str) -> JsonValue {
	JsonValue::object(vec![("type", ty.into()), ("description", desc.into())])
}

fn tool_def(
	name: &str,
	description: &str,
	properties: Vec<(&str, JsonValue)>,
	required: &[&str]
) -> JsonValue {
	let mut schema_fields = vec![
		("type", "object".into()),
		("properties", JsonValue::object(properties))
	];
	if !required.is_empty() {
		schema_fields.push((
			"required",
			JsonValue::Array(required.iter().copied().map(JsonValue::from).collect())
		));
	}
	JsonValue::object(vec![
		("name", name.into()),
		("description", description.into()),
		("inputSchema", JsonValue::object(schema_fields))
	])
}

fn tool_definitions() -> JsonValue {
	JsonValue::Array(vec![
		tool_def(
			"list_open_pdfs",
			"List all currently running tdf terminal PDF viewer windows with their PID, file path, currently visible pages, and active section.",
			vec![],
			&[]
		),
		tool_def(
			"get_current_view",
			"Get metadata and extracted text for the page(s) currently visible in the active tdf PDF viewer.",
			vec![
				(
					"pid",
					schema_prop(
						"integer",
						"Optional PID of a specific tdf window (defaults to most recently active)."
					)
				),
				(
					"include_surrounding",
					schema_prop(
						"boolean",
						"If true, also include one page before and after the visible page(s) for context."
					)
				)
			],
			&[]
		),
		tool_def(
			"render_page",
			"Render the currently visible PDF page(s) (or a specific page) as a PNG image so you can visually inspect diagrams, figures, tables, and math formulas.",
			vec![
				(
					"page",
					schema_prop(
						"integer",
						"Optional 1-based page number to render. Defaults to the currently visible page(s)."
					)
				),
				(
					"dpi",
					schema_prop(
						"number",
						"Render resolution in DPI (72-300, default 144)."
					)
				),
				(
					"pid",
					schema_prop("integer", "Optional PID of a specific tdf window.")
				)
			],
			&[]
		),
		tool_def(
			"get_pages",
			"Extract plain text from a specific 1-based page range (max 25 pages) of the currently open PDF.",
			vec![
				(
					"start_page",
					schema_prop("integer", "1-based starting page number.")
				),
				(
					"end_page",
					schema_prop(
						"integer",
						"Optional 1-based ending page number (inclusive). Defaults to start_page."
					)
				),
				(
					"pid",
					schema_prop("integer", "Optional PID of a specific tdf window.")
				)
			],
			&["start_page"]
		),
		tool_def(
			"get_toc",
			"Get the Table of Contents / outline of the currently open PDF with 1-based page numbers.",
			vec![(
				"pid",
				schema_prop("integer", "Optional PID of a specific tdf window.")
			)],
			&[]
		),
		tool_def(
			"search_pdf",
			"Fuzzy-search across every page of the currently open PDF (supports typos and multi-word queries) and return ranked matching lines with 1-based page numbers.",
			vec![
				("query", schema_prop("string", "Fuzzy search query.")),
				(
					"max_results",
					schema_prop("integer", "Maximum matches to return (1-100, default 25).")
				),
				(
					"pid",
					schema_prop("integer", "Optional PID of a specific tdf window.")
				)
			],
			&["query"]
		),
		tool_def(
			"jump_to_page",
			"Navigate the live tdf PDF viewer window directly to a 1-based page number.",
			vec![
				("page", schema_prop("integer", "1-based target page number.")),
				(
					"highlight",
					schema_prop(
						"string",
						"Optional search query to highlight in the viewer after jumping."
					)
				),
				(
					"pid",
					schema_prop("integer", "Optional PID of a specific tdf window.")
				)
			],
			&["page"]
		),
		tool_def(
			"highlight_search",
			"Highlight fuzzy matches for a query directly on pages in the live tdf window (empty string clears highlights).",
			vec![
				(
					"query",
					schema_prop(
						"string",
						"Search query to highlight, or empty string to clear."
					)
				),
				(
					"pid",
					schema_prop("integer", "Optional PID of a specific tdf window.")
				)
			],
			&["query"]
		)
	])
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn mcp_initialize_and_tools_list() {
		let init_resp = handle_jsonrpc_message(
			r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1.0"}}}"#
		)
		.expect("initialize should produce a response");

		assert_eq!(
			init_resp
				.get("result")
				.and_then(|r| r.get("protocolVersion"))
				.and_then(JsonValue::as_str),
			Some("2025-03-26"),
			"should echo negotiated protocol version"
		);

		// Notification without id produces no response.
		assert!(
			handle_jsonrpc_message(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
				.is_none(),
			"notifications should not return a response"
		);

		let list_resp = handle_jsonrpc_message(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
			.expect("tools/list should produce a response");
		let tools = list_resp
			.get("result")
			.and_then(|r| r.get("tools"))
			.and_then(JsonValue::as_array)
			.expect("tools/list should return tools array");
		assert_eq!(tools.len(), 8, "should expose all 8 MCP tools");
	}
}
