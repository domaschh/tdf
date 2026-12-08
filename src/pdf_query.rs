use std::path::Path;

use mupdf::{Colorspace, Document, Matrix, TextPageFlags};

use crate::{
	fuzzy,
	renderer::{TocEntry, extract_page_lines, flatten_outlines}
};

#[derive(Debug, Clone)]
pub struct PdfSearchHit {
	pub page: usize,
	pub score: i32,
	pub line: String
}

fn open_doc(path: &Path) -> Result<Document, String> {
	#[cfg(windows)]
	let opened = Document::open(&*path.to_string_lossy());
	#[cfg(not(windows))]
	let opened = Document::open(path);

	opened.map_err(|e| format!("Failed to open PDF {}: {e}", path.display()))
}

/// Extracts plain text for each requested 1-based page number.
pub fn extract_pages_text(path: &Path, pages_1based: &[usize]) -> Result<Vec<(usize, String)>, String> {
	let doc = open_doc(path)?;
	let n_pages = doc
		.page_count()
		.map_err(|e| format!("Failed to read page count: {e}"))? as usize;

	let mut out = Vec::with_capacity(pages_1based.len());
	for &page_num in pages_1based {
		if page_num == 0 || page_num > n_pages {
			return Err(format!(
				"Page {page_num} is out of range (document has {n_pages} pages)"
			));
		}
		let page = doc
			.load_page((page_num - 1) as i32)
			.map_err(|e| format!("Failed to load page {page_num}: {e}"))?;
		let text_page = page
			.to_text_page(TextPageFlags::empty())
			.map_err(|e| format!("Failed to extract text for page {page_num}: {e}"))?;
		let text = text_page
			.to_text()
			.map_err(|e| format!("Failed to convert page {page_num} to text: {e}"))?;
		out.push((page_num, text));
	}

	Ok(out)
}

/// Extracts the flattened Table of Contents (with 0-based page numbers in `TocEntry::page`).
pub fn extract_toc_from_file(path: &Path) -> Result<(usize, Vec<TocEntry>), String> {
	let doc = open_doc(path)?;
	let n_pages = doc
		.page_count()
		.map_err(|e| format!("Failed to read page count: {e}"))? as usize;
	let outlines = doc.outlines().unwrap_or_default();
	Ok((n_pages, flatten_outlines(&outlines, n_pages)))
}

/// Fuzzy-searches across every page of `path` and returns the top `max_results` matching lines.
pub fn fuzzy_search_pdf(
	path: &Path,
	query: &str,
	max_results: usize
) -> Result<Vec<PdfSearchHit>, String> {
	let trimmed = query.trim();
	if trimmed.is_empty() {
		return Ok(Vec::new());
	}

	let doc = open_doc(path)?;
	let n_pages = doc
		.page_count()
		.map_err(|e| format!("Failed to read page count: {e}"))? as usize;

	let mut hits = Vec::new();
	for page_idx in 0..n_pages {
		let Ok(page) = doc.load_page(page_idx as i32) else {
			continue;
		};
		let Ok(lines) = extract_page_lines(&page) else {
			continue;
		};
		for line in lines {
			if let Some(m) = fuzzy::fuzzy_match_line(trimmed, &line) {
				hits.push(PdfSearchHit {
					page: page_idx + 1,
					score: m.score,
					line
				});
			}
		}
	}

	hits.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.page.cmp(&b.page)));
	hits.truncate(max_results);
	Ok(hits)
}

/// Renders a single 1-based page of `path` to PNG bytes at the given DPI (clamped to 72..=300).
pub fn render_page_to_png(path: &Path, page_1based: usize, dpi: f32) -> Result<Vec<u8>, String> {
	let doc = open_doc(path)?;
	let n_pages = doc
		.page_count()
		.map_err(|e| format!("Failed to read page count: {e}"))? as usize;

	if page_1based == 0 || page_1based > n_pages {
		return Err(format!(
			"Page {page_1based} is out of range (document has {n_pages} pages)"
		));
	}

	let page = doc
		.load_page((page_1based - 1) as i32)
		.map_err(|e| format!("Failed to load page {page_1based}: {e}"))?;

	let scale = dpi.clamp(72.0, 300.0) / 72.0;
	let matrix = Matrix::new_scale(scale, scale);
	let pixmap = page
		.to_pixmap(&matrix, &Colorspace::device_rgb(), false, false)
		.map_err(|e| format!("Failed to render page {page_1based}: {e}"))?;

	let mut png_bytes = Vec::new();
	pixmap
		.write_to(&mut png_bytes, mupdf::ImageFormat::PNG)
		.map_err(|e| format!("Failed to encode PNG for page {page_1based}: {e}"))?;

	Ok(png_bytes)
}

/// Parses a 1-based page spec like `"17"` or `"17-19"` or `"17,19,21"`.
pub fn parse_page_spec(spec: &str) -> Result<Vec<usize>, String> {
	let mut pages = Vec::new();
	for part in spec.split(',') {
		let part = part.trim();
		if part.is_empty() {
			continue;
		}
		if let Some((start_s, end_s)) = part.split_once('-') {
			let start = start_s
				.trim()
				.parse::<usize>()
				.map_err(|e| format!("Invalid page number '{start_s}': {e}"))?;
			let end = end_s
				.trim()
				.parse::<usize>()
				.map_err(|e| format!("Invalid page number '{end_s}': {e}"))?;
			if start == 0 || end < start {
				return Err(format!("Invalid page range '{part}'"));
			}
			if end - start > 50 {
				return Err(format!("Page range '{part}' is too large (max 50 pages)"));
			}
			pages.extend(start..=end);
		} else {
			let p = part
				.parse::<usize>()
				.map_err(|e| format!("Invalid page number '{part}': {e}"))?;
			if p == 0 {
				return Err("Page numbers are 1-based".into());
			}
			pages.push(p);
		}
	}
	if pages.is_empty() {
		return Err("Empty page specification".into());
	}
	pages.sort_unstable();
	pages.dedup();
	Ok(pages)
}

#[must_use]
pub fn base64_encode(input: &[u8]) -> String {
	const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
	let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
	for chunk in input.chunks(3) {
		let b0 = chunk[0];
		let b1 = chunk.get(1).copied().unwrap_or(0);
		let b2 = chunk.get(2).copied().unwrap_or(0);

		out.push(char::from(TABLE[usize::from(b0 >> 2)]));
		out.push(char::from(
			TABLE[usize::from(((b0 & 0x03) << 4) | (b1 >> 4))]
		));
		if chunk.len() > 1 {
			out.push(char::from(
				TABLE[usize::from(((b1 & 0x0F) << 2) | (b2 >> 6))]
			));
		} else {
			out.push('=');
		}
		if chunk.len() > 2 {
			out.push(char::from(TABLE[usize::from(b2 & 0x3F)]));
		} else {
			out.push('=');
		}
	}
	out
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn base64_and_page_spec_work() {
		assert_eq!(base64_encode(b""), "", "empty base64");
		assert_eq!(base64_encode(b"f"), "Zg==", "1-byte base64");
		assert_eq!(base64_encode(b"fo"), "Zm8=", "2-byte base64");
		assert_eq!(base64_encode(b"foo"), "Zm9v", "3-byte base64");
		assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy", "6-byte base64");

		assert_eq!(
			parse_page_spec("17-19, 21").expect("valid page spec"),
			vec![17, 18, 19, 21],
			"range + single page should expand"
		);
	}

	#[test]
	fn renders_png_from_real_pdf() {
		let pdf_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("benches/geotopo.pdf");
		let png = render_page_to_png(&pdf_path, 1, 96.0).expect("should render page 1 PNG");
		assert!(
			png.starts_with(b"\x89PNG\r\n\x1a\n"),
			"output should have valid PNG header"
		);
	}
}
