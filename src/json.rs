use core::fmt::Write as _;

/// Minimal RFC 8259 JSON value used for IPC and MCP JSON-RPC communication with zero extra crates.
#[derive(Debug, Clone, PartialEq)]
pub enum JsonValue {
	Null,
	Bool(bool),
	Int(i64),
	Number(f64),
	String(String),
	Array(Vec<Self>),
	Object(Vec<(String, Self)>)
}

impl JsonValue {
	#[must_use]
	pub fn object(fields: Vec<(&str, Self)>) -> Self {
		Self::Object(
			fields
				.into_iter()
				.map(|(k, v)| (k.to_owned(), v))
				.collect()
		)
	}

	#[must_use]
	pub fn get(&self, key: &str) -> Option<&Self> {
		let Self::Object(fields) = self else {
			return None;
		};
		fields.iter().find(|(k, _)| k == key).map(|(_, v)| v)
	}

	#[must_use]
	pub fn as_str(&self) -> Option<&str> {
		match self {
			Self::String(s) => Some(s.as_str()),
			_ => None
		}
	}

	#[must_use]
	pub fn as_i64(&self) -> Option<i64> {
		match self {
			Self::Int(i) => Some(*i),
			Self::Number(f) if f.is_finite() && f.fract() == 0.0 => Some(*f as i64),
			_ => None
		}
	}

	#[must_use]
	pub fn as_u64(&self) -> Option<u64> {
		self.as_i64().and_then(|v| u64::try_from(v).ok())
	}

	#[must_use]
	pub fn as_usize(&self) -> Option<usize> {
		self.as_i64().and_then(|v| usize::try_from(v).ok())
	}

	#[must_use]
	pub fn as_f64(&self) -> Option<f64> {
		match self {
			Self::Int(i) => Some(*i as f64),
			Self::Number(f) => Some(*f),
			_ => None
		}
	}

	#[must_use]
	pub const fn as_bool(&self) -> Option<bool> {
		match self {
			Self::Bool(b) => Some(*b),
			_ => None
		}
	}

	#[must_use]
	pub fn as_array(&self) -> Option<&[Self]> {
		match self {
			Self::Array(arr) => Some(arr.as_slice()),
			_ => None
		}
	}

	#[must_use]
	pub fn to_json_string(&self) -> String {
		let mut out = String::new();
		self.write_to(&mut out);
		out
	}

	fn write_to(&self, out: &mut String) {
		match self {
			Self::Null => out.push_str("null"),
			Self::Bool(true) => out.push_str("true"),
			Self::Bool(false) => out.push_str("false"),
			Self::Int(i) => {
				let _ = write!(out, "{i}");
			}
			Self::Number(f) => {
				if f.is_finite() {
					let _ = write!(out, "{f}");
				} else {
					out.push_str("null");
				}
			}
			Self::String(s) => write_escaped_string(s, out),
			Self::Array(items) => {
				out.push('[');
				for (idx, item) in items.iter().enumerate() {
					if idx > 0 {
						out.push(',');
					}
					item.write_to(out);
				}
				out.push(']');
			}
			Self::Object(fields) => {
				out.push('{');
				for (idx, (key, val)) in fields.iter().enumerate() {
					if idx > 0 {
						out.push(',');
					}
					write_escaped_string(key, out);
					out.push(':');
					val.write_to(out);
				}
				out.push('}');
			}
		}
	}
}

impl From<&str> for JsonValue {
	fn from(value: &str) -> Self {
		Self::String(value.to_owned())
	}
}

impl From<String> for JsonValue {
	fn from(value: String) -> Self {
		Self::String(value)
	}
}

impl From<bool> for JsonValue {
	fn from(value: bool) -> Self {
		Self::Bool(value)
	}
}

impl From<i64> for JsonValue {
	fn from(value: i64) -> Self {
		Self::Int(value)
	}
}

impl From<usize> for JsonValue {
	fn from(value: usize) -> Self {
		i64::try_from(value).map_or_else(|_| Self::Number(value as f64), Self::Int)
	}
}

impl From<u32> for JsonValue {
	fn from(value: u32) -> Self {
		Self::Int(i64::from(value))
	}
}

impl From<u128> for JsonValue {
	fn from(value: u128) -> Self {
		i64::try_from(value).map_or_else(|_| Self::Number(value as f64), Self::Int)
	}
}

fn write_escaped_string(s: &str, out: &mut String) {
	out.push('"');
	for ch in s.chars() {
		match ch {
			'"' => out.push_str("\\\""),
			'\\' => out.push_str("\\\\"),
			'\x08' => out.push_str("\\b"),
			'\x0c' => out.push_str("\\f"),
			'\n' => out.push_str("\\n"),
			'\r' => out.push_str("\\r"),
			'\t' => out.push_str("\\t"),
			c if c < '\x20' => {
				let _ = write!(out, "\\u{:04x}", u32::from(c));
			}
			c => out.push(c)
		}
	}
	out.push('"');
}

/// Parses a single JSON value from `input`.
pub fn parse(input: &str) -> Result<JsonValue, String> {
	let mut parser = Parser::new(input);
	let val = parser.parse_value()?;
	parser.skip_ws();
	if parser.pos < parser.bytes.len() {
		return Err(format!("trailing characters at byte {}", parser.pos));
	}
	Ok(val)
}

struct Parser<'a> {
	bytes: &'a [u8],
	pos: usize
}

impl<'a> Parser<'a> {
	const fn new(input: &'a str) -> Self {
		Self {
			bytes: input.as_bytes(),
			pos: 0
		}
	}

	fn skip_ws(&mut self) {
		while self.pos < self.bytes.len()
			&& matches!(self.bytes[self.pos], b' ' | b'\t' | b'\r' | b'\n')
		{
			self.pos += 1;
		}
	}

	fn peek(&self) -> Option<u8> {
		self.bytes.get(self.pos).copied()
	}

	fn parse_value(&mut self) -> Result<JsonValue, String> {
		self.skip_ws();
		let Some(b) = self.peek() else {
			return Err("unexpected end of JSON input".into());
		};
		match b {
			b'n' => self.expect_literal(b"null").map(|()| JsonValue::Null),
			b't' => self
				.expect_literal(b"true")
				.map(|()| JsonValue::Bool(true)),
			b'f' => self
				.expect_literal(b"false")
				.map(|()| JsonValue::Bool(false)),
			b'"' => self.parse_string().map(JsonValue::String),
			b'[' => self.parse_array(),
			b'{' => self.parse_object(),
			b'-' | b'0'..=b'9' => self.parse_number(),
			_ => Err(format!("unexpected byte 0x{b:02x} at position {}", self.pos))
		}
	}

	fn expect_literal(&mut self, lit: &[u8]) -> Result<(), String> {
		if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
			self.pos += lit.len();
			Ok(())
		} else {
			Err(format!("invalid literal at byte {}", self.pos))
		}
	}

	fn parse_string(&mut self) -> Result<String, String> {
		if self.peek() != Some(b'"') {
			return Err(format!("expected '\"' at byte {}", self.pos));
		}
		self.pos += 1;
		let mut out = String::new();

		while self.pos < self.bytes.len() {
			let b = self.bytes[self.pos];
			match b {
				b'"' => {
					self.pos += 1;
					return Ok(out);
				}
				b'\\' => {
					self.pos += 1;
					let esc = *self
						.bytes
						.get(self.pos)
						.ok_or_else(|| "unterminated escape sequence".to_owned())?;
					self.pos += 1;
					match esc {
						b'"' => out.push('"'),
						b'\\' => out.push('\\'),
						b'/' => out.push('/'),
						b'b' => out.push('\x08'),
						b'f' => out.push('\x0c'),
						b'n' => out.push('\n'),
						b'r' => out.push('\r'),
						b't' => out.push('\t'),
						b'u' => {
							let code_unit = self.parse_hex_u16()?;
							if (0xD800..=0xDBFF).contains(&code_unit) {
								if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
									return Err("unpaired high surrogate in JSON string".into());
								}
								self.pos += 2;
								let low = self.parse_hex_u16()?;
								if !(0xDC00..=0xDFFF).contains(&low) {
									return Err("invalid low surrogate in JSON string".into());
								}
								let combined = 0x1_0000
									+ ((u32::from(code_unit - 0xD800) << 10)
										| u32::from(low - 0xDC00));
								let ch = char::from_u32(combined)
									.ok_or_else(|| "invalid unicode scalar".to_owned())?;
								out.push(ch);
							} else {
								let ch = char::from_u32(u32::from(code_unit))
									.ok_or_else(|| "invalid unicode escape".to_owned())?;
								out.push(ch);
							}
						}
						_ => return Err(format!("invalid escape '\\{}'", char::from(esc)))
					}
				}
				0x00..=0x1F => return Err("unescaped control character in JSON string".into()),
				_ => {
					let rest = core::str::from_utf8(&self.bytes[self.pos..])
						.map_err(|e| format!("invalid UTF-8 in JSON string: {e}"))?;
					let ch = rest
						.chars()
						.next()
						.ok_or_else(|| "invalid UTF-8 in JSON string".to_owned())?;
					out.push(ch);
					self.pos += ch.len_utf8();
				}
			}
		}

		Err("unterminated JSON string".into())
	}

	fn parse_hex_u16(&mut self) -> Result<u16, String> {
		let slice = self
			.bytes
			.get(self.pos..self.pos + 4)
			.ok_or_else(|| "short \\u escape".to_owned())?;
		let mut val = 0u16;
		for &b in slice {
			let digit = match b {
				b'0'..=b'9' => u16::from(b - b'0'),
				b'a'..=b'f' => u16::from(b - b'a' + 10),
				b'A'..=b'F' => u16::from(b - b'A' + 10),
				_ => return Err("invalid hex digit in \\u escape".into())
			};
			val = (val << 4) | digit;
		}
		self.pos += 4;
		Ok(val)
	}

	fn parse_number(&mut self) -> Result<JsonValue, String> {
		let start = self.pos;
		if self.peek() == Some(b'-') {
			self.pos += 1;
		}
		while self.peek().is_some_and(|b| b.is_ascii_digit()) {
			self.pos += 1;
		}
		let mut is_float = false;
		if self.peek() == Some(b'.') {
			is_float = true;
			self.pos += 1;
			while self.peek().is_some_and(|b| b.is_ascii_digit()) {
				self.pos += 1;
			}
		}
		if matches!(self.peek(), Some(b'e' | b'E')) {
			is_float = true;
			self.pos += 1;
			if matches!(self.peek(), Some(b'+' | b'-')) {
				self.pos += 1;
			}
			while self.peek().is_some_and(|b| b.is_ascii_digit()) {
				self.pos += 1;
			}
		}
		let raw = core::str::from_utf8(&self.bytes[start..self.pos])
			.map_err(|e| format!("invalid UTF-8 in JSON number: {e}"))?;
		if !is_float && let Ok(i) = raw.parse::<i64>() {
			return Ok(JsonValue::Int(i));
		}
		let f = raw
			.parse::<f64>()
			.map_err(|e| format!("invalid JSON number '{raw}': {e}"))?;
		Ok(JsonValue::Number(f))
	}

	fn parse_array(&mut self) -> Result<JsonValue, String> {
		self.pos += 1; // '['
		let mut items = Vec::new();
		self.skip_ws();
		if self.peek() == Some(b']') {
			self.pos += 1;
			return Ok(JsonValue::Array(items));
		}
		loop {
			items.push(self.parse_value()?);
			self.skip_ws();
			match self.peek() {
				Some(b',') => self.pos += 1,
				Some(b']') => {
					self.pos += 1;
					return Ok(JsonValue::Array(items));
				}
				_ => return Err(format!("expected ',' or ']' at byte {}", self.pos))
			}
		}
	}

	fn parse_object(&mut self) -> Result<JsonValue, String> {
		self.pos += 1; // '{'
		let mut fields = Vec::new();
		self.skip_ws();
		if self.peek() == Some(b'}') {
			self.pos += 1;
			return Ok(JsonValue::Object(fields));
		}
		loop {
			self.skip_ws();
			let key = self.parse_string()?;
			self.skip_ws();
			if self.peek() != Some(b':') {
				return Err(format!("expected ':' at byte {}", self.pos));
			}
			self.pos += 1;
			let val = self.parse_value()?;
			fields.push((key, val));
			self.skip_ws();
			match self.peek() {
				Some(b',') => self.pos += 1,
				Some(b'}') => {
					self.pos += 1;
					return Ok(JsonValue::Object(fields));
				}
				_ => return Err(format!("expected ',' or '}}' at byte {}", self.pos))
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn roundtrip_complex_json() {
		let val = JsonValue::object(vec![
			("jsonrpc", "2.0".into()),
			("id", 42usize.into()),
			("ok", true.into()),
			("empty", JsonValue::Null),
			("text", "line1\n\"quoted\" \\ tab\t日本語 😀".into()),
			(
				"pages",
				JsonValue::Array(vec![17usize.into(), 18usize.into()])
			)
		]);

		let encoded = val.to_json_string();
		let decoded = parse(&encoded).expect("should parse serialized JSON");
		assert_eq!(decoded, val, "roundtrip JSON should match exactly");
	}

	#[test]
	fn parses_surrogate_pairs_and_numbers() {
		let parsed = parse(r#"{"emoji":"\uD83D\uDE00","neg":-7,"flt":1.5}"#)
			.expect("should parse surrogate pair");
		assert_eq!(
			parsed.get("emoji").and_then(JsonValue::as_str),
			Some("😀"),
			"surrogate pair should decode to emoji"
		);
		assert_eq!(
			parsed.get("neg").and_then(JsonValue::as_i64),
			Some(-7),
			"negative int should parse"
		);
		assert_eq!(
			parsed.get("flt").and_then(JsonValue::as_f64),
			Some(1.5),
			"float should parse"
		);
	}
}
