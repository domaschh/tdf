use std::{
	borrow::Cow,
	io::Cursor,
	num::{NonZeroU32, NonZeroUsize},
	sync::atomic::{AtomicU64, Ordering},
	time::{SystemTime, UNIX_EPOCH}
};

use flume::{Receiver, SendError, Sender, TryRecvError};
use futures_util::stream::StreamExt as _;
use image::{DynamicImage, RgbaImage, codecs::pnm::PnmDecoder};
use kittage::{ImageDimensions, NumberOrId, PixelFormat, medium::Medium};
use ratatui::prelude::Size;
use ratatui_image::{
	Resize,
	picker::{Picker, ProtocolType},
	protocol::Protocol
};
use rayon::iter::{IndexedParallelIterator as _, ParallelIterator as _};
use rayon::slice::ParallelSlice as _;
use rayon::slice::ParallelSliceMut as _;

use crate::{
	renderer::{PageInfo, RenderError, fill_default},
	skip::InterleavedAroundWithMax
};

static SHM_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
pub enum MaybeTransferred {
	NotYet(kittage::image::Image<'static>),
	Transferred(kittage::ImageId)
}

// #[derive(Debug)]
pub enum ConvertedImage {
	Generic(Protocol),
	Kitty {
		img: MaybeTransferred,
		cell_w: u16,
		cell_h: u16
	}
}

impl ConvertedImage {
	#[must_use]
	pub fn w_h(&self) -> (u16, u16) {
		match self {
			Self::Generic(prot) => {
				let Size { width, height } = prot.size();
				(width, height)
			}
			Self::Kitty {
				img: _,
				cell_w,
				cell_h
			} => (*cell_w, *cell_h)
		}
	}
}

pub struct ConvertedPage {
	pub page: ConvertedImage,
	pub num: usize,
	pub num_results: usize
}

pub enum ConverterMsg {
	NumPages(usize),
	GoToPage(usize),
	AddImg(PageInfo)
}

pub async fn run_conversion_loop(
	sender: Sender<Result<ConvertedPage, RenderError>>,
	receiver: Receiver<ConverterMsg>,
	picker: Picker,
	prerender: usize,
	shms_work: bool,
	initial_page: usize
) -> Result<(), Box<SendError<Result<ConvertedPage, RenderError>>>> {
	let mut images = vec![];
	let mut page: usize = initial_page;
	let pid = std::process::id();
	let start_micros = SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap_or_default()
		.as_micros() as u64;
	let session_salt = (u64::from(pid) ^ start_micros) & 0xF_FFFF;

	fn next_page(
		images: &mut [Option<PageInfo>],
		picker: &Picker,
		page: usize,
		iteration: &mut usize,
		prerender: usize,
		session_salt: u64,
		shms_work: bool
	) -> Result<Option<ConvertedPage>, RenderError> {
		if images.is_empty() || *iteration >= prerender {
			return Ok(None);
		}

		// This kinda mimics the way the renderer alternates between going above and below the
		// current page (within the bounds of how many pages there are) until we've done 20
		let idx_start = page.saturating_sub(prerender / 2);
		let idx_end = idx_start.saturating_add(prerender).min(images.len());

		// If there's none to render, then why bother.
		let Some(idx_end) = NonZeroUsize::new(idx_end) else {
			return Ok(None);
		};

		// then we go through all the indices available to us and find the first one that has an
		// image available to steal
		let Some((page_info, new_iter, page_num)) =
			InterleavedAroundWithMax::new(page, idx_start, idx_end)
				.enumerate()
				.take(prerender)
				// .skip(*iteration)
				.find_map(|(i_idx, p_idx)| images[p_idx].take().map(|p| (p, i_idx, p_idx)))
		else {
			return Ok(None);
		};

		let decoder = PnmDecoder::new(Cursor::new(&page_info.img_data.pixels)).map_err(|e| {
			RenderError::Converting(format!(
				"The image data provided from mupdf was not in pnm format ({e}); don't know how to convert"
			))
		})?;

		// The image we get should always already be `ImageRgb8`, so this `into` shouldn't do any
		// conversions or anything, but just in case some underlying detail of mupdf or image
		// changes, we do the `into` instead of just `match + unreachable!()` to avoid panicking
		let mut dyn_img = DynamicImage::from_decoder(decoder)
			.map_err(|e| RenderError::Converting(format!("Can't load image: {e}")))?
			.into_rgb8();

		let img_size = Size {
			width: page_info.img_data.cell_w,
			height: page_info.img_data.cell_h
		};

		let txt_img = if page_info.transparent_dark {
			let width = dyn_img.width();
			let height = dyn_img.height();
			let mut rgba = rgb_image_to_transparent_dark(&dyn_img, page_info.fg_rgb);

			for quad in &*page_info.result_rects {
				rgba.par_enumerate_pixels_mut()
					.filter(|(x, y, _)| {
						*x > quad.ul_x && *x < quad.lr_x && *y > quad.ul_y && *y < quad.lr_y
					})
					.for_each(|(_, _, px)| {
						// Composite warm translucent gold highlight behind transparent text.
						let [r, g, b, a] = px.0;
						if a < 96 {
							px.0 = [220, 175, 35, 130];
						} else {
							px.0 = [r.saturating_add(30), g.saturating_add(20), b / 2, a.max(220)];
						}
					});
			}

			match picker.protocol_type() {
				ProtocolType::Kitty => {
					let num_or_id =
						NumberOrId::Id(NonZeroU32::MIN.saturating_add(page_num as u32));
					let img = build_kitty_image(
						width,
						height,
						rgba.into_raw(),
						true,
						num_or_id,
						session_salt,
						shms_work
					)?;
					ConvertedImage::Kitty {
						img: MaybeTransferred::NotYet(img),
						cell_w: page_info.img_data.cell_w,
						cell_h: page_info.img_data.cell_h
					}
				}
				_ => ConvertedImage::Generic(
					picker
						.new_protocol(DynamicImage::ImageRgba8(rgba), img_size, Resize::Crop(None))
						.map_err(|e| {
							RenderError::Converting(format!(
								"Couldn't convert DynamicImage to ratatui image: {e}"
							))
						})?
				)
			}
		} else {
			for quad in &*page_info.result_rects {
				dyn_img
					.par_enumerate_pixels_mut()
					.filter(|(x, y, _)| {
						*x > quad.ul_x && *x < quad.lr_x && *y > quad.ul_y && *y < quad.lr_y
					})
					.for_each(|(_, _, px)| px.0[2] = px.0[2].saturating_sub(u8::MAX / 2));
			}

			match picker.protocol_type() {
				ProtocolType::Kitty => {
					let width = dyn_img.width();
					let height = dyn_img.height();
					// if ur pdf has 4 billion pages then you deserve to suffer
					let num_or_id =
						NumberOrId::Id(NonZeroU32::MIN.saturating_add(page_num as u32));
					let img = build_kitty_image(
						width,
						height,
						dyn_img.into_raw(),
						false,
						num_or_id,
						session_salt,
						shms_work
					)?;

					ConvertedImage::Kitty {
						img: MaybeTransferred::NotYet(img),
						cell_w: page_info.img_data.cell_w,
						cell_h: page_info.img_data.cell_h
					}
				}
				_ => ConvertedImage::Generic(
					picker
						.new_protocol(
							DynamicImage::ImageRgb8(dyn_img),
							img_size,
							Resize::Crop(None)
						)
						.map_err(|e| {
							RenderError::Converting(format!(
								"Couldn't convert DynamicImage to ratatui image: {e}"
							))
						})?
				)
			}
		};

		log::debug!(
			"got converted page for num {} with results {:?}",
			page_info.page_num,
			page_info.result_rects
		);

		// update the iteration to the iteration that we stole this image from
		*iteration = new_iter;

		Ok(Some(ConvertedPage {
			page: txt_img,
			num: page_info.page_num,
			num_results: page_info.result_rects.len()
		}))
	}

	fn handle_notif(msg: ConverterMsg, images: &mut Vec<Option<PageInfo>>, page: &mut usize) {
		match msg {
			ConverterMsg::AddImg(img) => {
				let page_num = img.page_num;
				images[page_num] = Some(img);
			}
			ConverterMsg::NumPages(n_pages) => {
				fill_default(images, n_pages);
				*page = if n_pages > 0 {
					(*page).min(n_pages - 1)
				} else {
					0
				};
			}
			ConverterMsg::GoToPage(new_page) => *page = new_page
		}
	}

	'outer: loop {
		let mut iteration = 0;
		loop {
			match receiver.try_recv() {
				Ok(msg) => {
					handle_notif(msg, &mut images, &mut page);
					continue 'outer;
				}
				Err(TryRecvError::Empty) => (),
				// if it's disconnected, we're done. just return.
				Err(TryRecvError::Disconnected) => return Ok(())
			}

			match next_page(
				&mut images,
				&picker,
				page,
				&mut iteration,
				prerender,
				session_salt,
				shms_work
			) {
				Ok(None) => break,
				Ok(Some(img)) => sender.send(Ok(img))?,
				Err(e) => sender.send(Err(e))?
			}
		}

		let Some(msg) = receiver.stream().next().await else {
			break;
		};

		handle_notif(msg, &mut images, &mut page);
	}

	Ok(())
}

#[expect(clippy::unnecessary_wraps)]
fn build_kitty_image(
	width: u32,
	height: u32,
	raw: Vec<u8>,
	is_rgba: bool,
	num_or_id: NumberOrId,
	session_salt: u64,
	shms_work: bool
) -> Result<kittage::image::Image<'static>, RenderError> {
	let dims = ImageDimensions { width, height };
	let format = if is_rgba {
		PixelFormat::Rgba32(dims, None)
	} else {
		PixelFormat::Rgb24(dims, None)
	};

	#[cfg(unix)]
	{
		let mut created_shm = None;
		if shms_work {
			for _ in 0..4 {
				let seq = SHM_COUNTER.fetch_add(1, Ordering::Relaxed);
				// Keep shm name well under macOS's 31-byte PSHMNAMLEN limit.
				let shm_name = format!("/tdf_{session_salt:05x}_{seq:x}");
				match kittage::medium::SharedMemObject::create_new(&shm_name, raw.len()) {
					Ok(mut obj) => {
						if let Err(e) = obj.copy_in_buf(&raw) {
							log::warn!(
								"Couldn't copy image data into shm {shm_name}: {e}; falling back to direct transfer"
							);
							break;
						}
						created_shm = Some(obj);
						break;
					}
					Err(e) if e.err.kind() == std::io::ErrorKind::AlreadyExists => (),
					Err(e) => {
						log::warn!(
							"Couldn't create shm {shm_name}: {e}; falling back to direct transfer"
						);
						break;
					}
				}
			}
		}

		let medium = match created_shm {
			Some(obj) => Medium::SharedMemObject(obj),
			None => Medium::Direct {
				chunk_size: None,
				data: Cow::Owned(raw)
			}
		};

		Ok(kittage::image::Image {
			num_or_id,
			format,
			medium
		})
	}

	#[cfg(not(unix))]
	{
		let _ = (session_salt, shms_work);
		Ok(kittage::image::Image {
			num_or_id,
			format,
			medium: Medium::Direct {
				chunk_size: None,
				data: Cow::Owned(raw)
			}
		})
	}
}

/// Converts a white-paper RGB PDF page into a transparent RGBA32 dark-mode image:
/// - Pure/near-white paper becomes fully transparent (`alpha = 0`), letting the terminal
///   background (including blur/transparency/themes) shine straight through.
/// - Black text and anti-aliased gray edges become crisp light text (`fg_rgb`) with
///   mathematically exact anti-aliased alpha and zero white halos.
/// - Colored diagrams, links, and syntax highlights keep their hue while lifting dark colors
///   for comfortable contrast on dark backgrounds.
fn rgb_image_to_transparent_dark(src: &image::RgbImage, fg_rgb: [u8; 3]) -> RgbaImage {
	let width = src.width();
	let height = src.height();
	let src_raw = src.as_raw();
	let mut dst_raw = vec![0u8; (width as usize) * (height as usize) * 4];

	let fg_r = f32::from(fg_rgb[0]) / 255.0;
	let fg_g = f32::from(fg_rgb[1]) / 255.0;
	let fg_b = f32::from(fg_rgb[2]) / 255.0;

	dst_raw
		.par_chunks_exact_mut(4)
		.zip(src_raw.par_chunks_exact(3))
		.for_each(|(dst, rgb)| {
			let rgba = pixel_to_transparent_dark([rgb[0], rgb[1], rgb[2]], [fg_r, fg_g, fg_b]);
			dst.copy_from_slice(&rgba);
		});

	RgbaImage::from_raw(width, height, dst_raw)
		.expect("RGBA buffer length always matches width * height * 4")
}

#[inline]
fn pixel_to_transparent_dark([r, g, b]: [u8; 3], [fg_r, fg_g, fg_b]: [f32; 3]) -> [u8; 4] {
	let min_c = r.min(g).min(b);
	// Snap white / near-white paper (e.g. #fcfcfc..#ffffff) to full transparency.
	if min_c >= 252 {
		return [0, 0, 0, 0];
	}

	let alpha = 255 - min_c;
	let a_f = f32::from(alpha);
	let min_f = f32::from(min_c);

	// Un-premultiply ink color from white paper so anti-aliased edges have zero white halo.
	let ir = (f32::from(r) - min_f) / a_f;
	let ig = (f32::from(g) - min_f) / a_f;
	let ib = (f32::from(b) - min_f) / a_f;
	let max_i = ir.max(ig).max(ib);

	let shift = 1.0 - max_i;
	let out_r = shift.mul_add(fg_r, ir).clamp(0.0, 1.0);
	let out_g = shift.mul_add(fg_g, ig).clamp(0.0, 1.0);
	let out_b = shift.mul_add(fg_b, ib).clamp(0.0, 1.0);

	[
		(out_r * 255.0).round() as u8,
		(out_g * 255.0).round() as u8,
		(out_b * 255.0).round() as u8,
		alpha
	]
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn transparent_dark_pixel_transform() {
		let fg = [238.0 / 255.0, 240.0 / 255.0, 245.0 / 255.0];

		assert_eq!(
			pixel_to_transparent_dark([255, 255, 255], fg),
			[0, 0, 0, 0],
			"white paper should be fully transparent"
		);
		assert_eq!(
			pixel_to_transparent_dark([0, 0, 0], fg),
			[238, 240, 245, 255],
			"black text should become crisp opaque foreground color"
		);

		let aa_edge = pixel_to_transparent_dark([128, 128, 128], fg);
		assert_eq!(
			aa_edge,
			[238, 240, 245, 127],
			"anti-aliased gray edge should preserve fg color with proportional alpha"
		);

		let red = pixel_to_transparent_dark([255, 0, 0], fg);
		assert_eq!(red, [255, 0, 0, 255], "pure red diagram should stay red");

		let red_edge = pixel_to_transparent_dark([255, 128, 128], fg);
		assert_eq!(
			red_edge,
			[255, 0, 0, 127],
			"anti-aliased red edge should stay pure red with 50% alpha (no white halo)"
		);
	}
}
