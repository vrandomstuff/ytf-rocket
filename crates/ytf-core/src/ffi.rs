use crate::cors::{CORSToken, defaultAvatar, generateCorsUrl, rewriteUrls};
use crate::hls::{M3u8, getM3u8};
use crate::wrappers::{Channel, Video, getChannelMetadata, ytSearch};
use crate::{ApiError, Innertube};
use moka::future::Cache;
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::ptr;
use std::time::Duration;
use tokio::runtime::Runtime;
use tokio::sync::OnceCell;

// Opaque handle owned by the C caller. Holds the tokio runtime, the lazily
// created Innertube client, caches, and the signing key used for CORS URLs.
pub struct YtfContext {
	runtime: Runtime,
	innertube: OnceCell<Innertube>,
	searchCache: Cache<(String, u64), Vec<Video>>,
	searchTokenCache: Cache<(String, u64), String>,
	channelCache: Cache<String, Channel>,
	m3u8Cache: Cache<String, M3u8>,
	keyString: String
}

#[repr(C)]
pub enum YtfStatus {
	Ok = 0,
	BadRequest = 1,
	ServiceUnavailable = 2,
	BadGateway = 3,
	Internal = 4,
	NullPointer = 5
}

fn clearError(outError: *mut *mut c_char) {
	if !outError.is_null() {
		unsafe {
			*outError = ptr::null_mut();
		}
	}
}

fn setError(
	outError: *mut *mut c_char,
	message: impl Into<String>
) {
	if outError.is_null() {
		return;
	}
	let cString = CString::new(message.into().replace('\0', "")).unwrap_or_else(|_| CString::new("unknown error").unwrap());
	unsafe {
		*outError = cString.into_raw();
	}
}

fn cStrToString(ptrValue: *const c_char) -> Result<String, String> {
	if ptrValue.is_null() {
		return Err("null pointer".to_string());
	}
	let cStr = unsafe { CStr::from_ptr(ptrValue) };
	return cStr.to_str().map(|s| s.to_string()).map_err(|e| e.to_string());
}

fn returnString(
	value: String,
	outError: *mut *mut c_char
) -> *mut c_char {
	clearError(outError);
	match CString::new(value) {
		Ok(cString) => return cString.into_raw(),
		Err(e) => {
			setError(outError, e.to_string());
			return ptr::null_mut();
		}
	}
}

fn returnBytes(
	value: Vec<u8>,
	outLen: *mut usize,
	outError: *mut *mut c_char
) -> *mut u8 {
	clearError(outError);
	if outLen.is_null() {
		setError(outError, "outLen is null");
		return ptr::null_mut();
	}
	let mut boxed = value.into_boxed_slice();
	let len = boxed.len();
	let data = boxed.as_mut_ptr();
	std::mem::forget(boxed);
	unsafe {
		*outLen = len;
	}
	return data;
}

async fn getInnertube(ctx: &YtfContext) -> Result<&Innertube, ApiError> {
	return ctx
		.innertube
		.get_or_try_init(|| async { Innertube::new().await.map_err(|e| ApiError::serviceUnavailable(e.to_string())) })
		.await;
}

// Run blocking FFI work on a dedicated thread with a larger stack.
// The Windows UI thread (Flutter) has a small default stack, and debug async
// state machines can overflow it when polled via block_on on the caller thread.
fn runOnCallerStackThread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
	std::thread::Builder::new()
		.name("ytf-ffi".into())
		.stack_size(8 * 1024 * 1024)
		.spawn(f)
		.expect("failed to spawn ytf worker thread")
		.join()
		.unwrap_or_else(|payload| std::panic::resume_unwind(payload))
}

/// Create a new context. `keyString` is a hex string used to sign CORS tokens.
/// If `keyString` is null or empty, a random 32-byte key is generated.
/// Returns null on failure.
#[unsafe(no_mangle)]
pub extern "C" fn ytfContextNew(
	keyString: *const c_char,
	outError: *mut *mut c_char
) -> *mut YtfContext {
	clearError(outError);
	let runtime = match Runtime::new() {
		Ok(runtime) => runtime,
		Err(e) => {
			setError(outError, e.to_string());
			return ptr::null_mut();
		}
	};

	let key = if keyString.is_null() {
		String::new()
	} else {
		match cStrToString(keyString) {
			Ok(value) => value,
			Err(e) => {
				setError(outError, e);
				return ptr::null_mut();
			}
		}
	};

	let keyString = if key.is_empty() {
		let mut keyBytes = [0u8; 32];
		if let Err(e) = getrandom::fill(&mut keyBytes) {
			setError(outError, e.to_string());
			return ptr::null_mut();
		}
		hex::encode(keyBytes)
	} else {
		key
	};

	let context = YtfContext {
		runtime,
		innertube: OnceCell::new(),
		searchCache: Cache::builder().time_to_live(Duration::from_hours(1)).max_capacity(5000).build(),
		searchTokenCache: Cache::builder().time_to_live(Duration::from_hours(1)).max_capacity(5000).build(),
		channelCache: Cache::builder().max_capacity(5000).time_to_live(Duration::from_hours(24)).build(),
		m3u8Cache: Cache::builder().time_to_live(Duration::from_mins(20)).build(),
		keyString
	};

	return Box::into_raw(Box::new(context));
}

/// Free a context created by `ytfContextNew`.
#[unsafe(no_mangle)]
pub extern "C" fn ytfContextFree(ctx: *mut YtfContext) {
	if ctx.is_null() {
		return;
	}
	unsafe {
		drop(Box::from_raw(ctx));
	}
}

/// Free a string returned by this library.
#[unsafe(no_mangle)]
pub extern "C" fn ytfStringFree(s: *mut c_char) {
	if s.is_null() {
		return;
	}
	unsafe {
		drop(CString::from_raw(s));
	}
}

/// Free a byte buffer returned by this library.
#[unsafe(no_mangle)]
pub extern "C" fn ytfBytesFree(
	ptrValue: *mut u8,
	len: usize
) {
	if ptrValue.is_null() {
		return;
	}
	unsafe {
		let slice = std::slice::from_raw_parts_mut(ptrValue, len);
		drop(Box::from_raw(slice as *mut [u8]));
	}
}

/// Search YouTube. Returns a JSON array of `Video` objects. Caller frees with `ytfStringFree`.
/// If `rawUrls` is true, thumbnail/channel URLs are returned as raw upstream URLs instead of signed /api/v1/cors/ URLs.
#[unsafe(no_mangle)]
pub extern "C" fn ytfSearch(
	ctx: *mut YtfContext,
	query: *const c_char,
	page: u64,
	rawUrls: bool,
	outError: *mut *mut c_char
) -> *mut c_char {
	clearError(outError);
	if ctx.is_null() {
		setError(outError, "ctx is null");
		return ptr::null_mut();
	}
	let query = match cStrToString(query) {
		Ok(value) => value,
		Err(e) => {
			setError(outError, e);
			return ptr::null_mut();
		}
	};
	let ctxPtr = ctx as usize;
	let result = runOnCallerStackThread(move || {
		let ctx = unsafe { &*(ctxPtr as *mut YtfContext) };
		ctx.runtime.block_on(async {
			let yt = getInnertube(ctx).await?;
			return ytSearch(yt, query, page, &ctx.searchCache, &ctx.searchTokenCache, &ctx.keyString, rawUrls).await;
		})
	});
	match result {
		Ok(videos) => match serde_json::to_string(&videos) {
			Ok(json) => return returnString(json, outError),
			Err(e) => {
				setError(outError, e.to_string());
				return ptr::null_mut();
			}
		},
		Err(e) => {
			setError(outError, e.message);
			return ptr::null_mut();
		}
	}
}

/// Get channel metadata. Returns a JSON `Channel` object. Caller frees with `ytfStringFree`.
/// If `rawUrls` is true, avatar/banner URLs are returned as raw upstream URLs instead of signed /api/v1/cors/ URLs.
#[unsafe(no_mangle)]
pub extern "C" fn ytfChannelMetadata(
	ctx: *mut YtfContext,
	channelId: *const c_char,
	rawUrls: bool,
	outError: *mut *mut c_char
) -> *mut c_char {
	clearError(outError);
	if ctx.is_null() {
		setError(outError, "ctx is null");
		return ptr::null_mut();
	}
	let channelId = match cStrToString(channelId) {
		Ok(value) => value,
		Err(e) => {
			setError(outError, e);
			return ptr::null_mut();
		}
	};
	let ctxPtr = ctx as usize;
	let result = runOnCallerStackThread(move || {
		let ctx = unsafe { &*(ctxPtr as *mut YtfContext) };
		ctx.runtime.block_on(async {
			let yt = getInnertube(ctx).await?;
			return getChannelMetadata(yt, channelId, &ctx.channelCache, &ctx.keyString, rawUrls).await;
		})
	});
	match result {
		Ok(channel) => match serde_json::to_string(&channel) {
			Ok(json) => return returnString(json, outError),
			Err(e) => {
				setError(outError, e.to_string());
				return ptr::null_mut();
			}
		},
		Err(e) => {
			setError(outError, e.message);
			return ptr::null_mut();
		}
	}
}

/// Get m3u8 rendition info. Returns a JSON object with title/audio/video/videoRes/videoBandwidth.
/// Caller frees with `ytfStringFree`.
#[unsafe(no_mangle)]
pub extern "C" fn ytfGetM3u8(
	ctx: *mut YtfContext,
	videoId: *const c_char,
	outError: *mut *mut c_char
) -> *mut c_char {
	clearError(outError);
	if ctx.is_null() {
		setError(outError, "ctx is null");
		return ptr::null_mut();
	}
	let videoId = match cStrToString(videoId) {
		Ok(value) => value,
		Err(e) => {
			setError(outError, e);
			return ptr::null_mut();
		}
	};
	let ctxPtr = ctx as usize;
	let result = runOnCallerStackThread(move || {
		let ctx = unsafe { &*(ctxPtr as *mut YtfContext) };
		ctx.runtime.block_on(async {
			if let Some(cached) = ctx.m3u8Cache.get(&videoId).await {
				return Ok(cached);
			}
			let yt = getInnertube(ctx).await?;
			let fetched = getM3u8(yt, &videoId).await?;
			ctx.m3u8Cache.insert(videoId.clone(), fetched.clone()).await;
			return Ok::<M3u8, ApiError>(fetched);
		})
	});
	match result {
		Ok(m3u8) => {
			// M3u8 doesn't derive Serialize, so build JSON manually via a small struct-like map.
			let value = serde_json::json!({
				"title": m3u8.title,
				"audio": m3u8.audio,
				"video": m3u8.video,
				"videoRes": m3u8.videoRes,
				"videoBandwidth": m3u8.videoBandwidth
			});
			return returnString(value.to_string(), outError);
		}
		Err(e) => {
			setError(outError, e.message);
			return ptr::null_mut();
		}
	}
}

/// Get a rendered HLS master playlist for a video. `baseUrl` should be the
/// server origin (e.g. "https://example.com") and is prepended to signed /api/v1/cors/ URLs.
/// If `rawUrls` is true, the raw media URLs are returned instead of signed /api/v1/cors/ URLs.
/// Caller frees with `ytfStringFree`.
#[unsafe(no_mangle)]
pub extern "C" fn ytfGetM3u8Playlist(
	ctx: *mut YtfContext,
	videoId: *const c_char,
	baseUrl: *const c_char,
	rawUrls: bool,
	outError: *mut *mut c_char
) -> *mut c_char {
	clearError(outError);
	if ctx.is_null() {
		setError(outError, "ctx is null");
		return ptr::null_mut();
	}
	let videoId = match cStrToString(videoId) {
		Ok(value) => value,
		Err(e) => {
			setError(outError, e);
			return ptr::null_mut();
		}
	};
	let baseUrl = match cStrToString(baseUrl) {
		Ok(value) => value,
		Err(e) => {
			setError(outError, e);
			return ptr::null_mut();
		}
	};
	let ctxPtr = ctx as usize;
	let result = runOnCallerStackThread(move || {
		let ctx = unsafe { &*(ctxPtr as *mut YtfContext) };
		ctx.runtime.block_on(async {
			let m3u8: M3u8 = match ctx.m3u8Cache.get(&videoId).await {
				Some(cached) => cached,
				None => {
					let yt = getInnertube(ctx).await?;
					let fetched = getM3u8(yt, &videoId).await?;
					ctx.m3u8Cache.insert(videoId.clone(), fetched.clone()).await;
					fetched
				}
			};
			let audioUrl = if rawUrls { m3u8.audio } else { format!("{}{}", baseUrl, generateCorsUrl(m3u8.audio, &ctx.keyString, true, false)?) };
			let videoUrl = if rawUrls { m3u8.video } else { format!("{}{}", baseUrl, generateCorsUrl(m3u8.video, &ctx.keyString, true, false)?) };
			return Ok::<String, ApiError>(format!(
				"#EXTM3U\n#EXT-X-VERSION:4\n#VIDEO_TITLE:{}\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",NAME=\"Audio\",DEFAULT=YES,AUTOSELECT=YES,URI=\"{}\"\n#EXT-X-STREAM-INF:BANDWIDTH={},RESOLUTION={},AUDIO=\"audio\"\n{}",
				m3u8.title, audioUrl, m3u8.videoBandwidth, m3u8.videoRes, videoUrl
			));
		})
	});
	match result {
		Ok(playlist) => return returnString(playlist, outError),
		Err(e) => {
			setError(outError, e.message);
			return ptr::null_mut();
		}
	}
}

/// Generate a signed CORS proxy URL path (`/api/v1/cors/<token>`). Caller frees with `ytfStringFree`.
/// If `raw` is true, returns `url` unchanged.
#[unsafe(no_mangle)]
pub extern "C" fn ytfGenerateCorsUrl(
	url: *const c_char,
	keyString: *const c_char,
	rewriteContent: bool,
	raw: bool,
	outError: *mut *mut c_char
) -> *mut c_char {
	clearError(outError);
	let url = match cStrToString(url) {
		Ok(value) => value,
		Err(e) => {
			setError(outError, e);
			return ptr::null_mut();
		}
	};
	if raw {
		return returnString(url, outError);
	}
	let keyString = match cStrToString(keyString) {
		Ok(value) => value,
		Err(e) => {
			setError(outError, e);
			return ptr::null_mut();
		}
	};
	match generateCorsUrl(url, &keyString, rewriteContent, false) {
		Ok(value) => return returnString(value, outError),
		Err(e) => {
			setError(outError, e.message);
			return ptr::null_mut();
		}
	}
}

/// Create a signed CORS token as JSON. Caller frees with `ytfStringFree`.
#[unsafe(no_mangle)]
pub extern "C" fn ytfCorsTokenNew(
	url: *const c_char,
	keyString: *const c_char,
	rewriteContent: bool,
	outError: *mut *mut c_char
) -> *mut c_char {
	clearError(outError);
	let url = match cStrToString(url) {
		Ok(value) => value,
		Err(e) => {
			setError(outError, e);
			return ptr::null_mut();
		}
	};
	let keyString = match cStrToString(keyString) {
		Ok(value) => value,
		Err(e) => {
			setError(outError, e);
			return ptr::null_mut();
		}
	};
	match CORSToken::new(url, &keyString, rewriteContent) {
		Ok(token) => match serde_json::to_string(&token) {
			Ok(json) => return returnString(json, outError),
			Err(e) => {
				setError(outError, e.to_string());
				return ptr::null_mut();
			}
		},
		Err(e) => {
			setError(outError, e.message);
			return ptr::null_mut();
		}
	}
}

/// Verify a CORS token JSON string. Returns 1 if valid, 0 if invalid/expired, -1 on error.
#[unsafe(no_mangle)]
pub extern "C" fn ytfCorsTokenVerify(
	tokenJson: *const c_char,
	keyString: *const c_char,
	outError: *mut *mut c_char
) -> i32 {
	clearError(outError);
	let tokenJson = match cStrToString(tokenJson) {
		Ok(value) => value,
		Err(e) => {
			setError(outError, e);
			return -1;
		}
	};
	let keyString = match cStrToString(keyString) {
		Ok(value) => value,
		Err(e) => {
			setError(outError, e);
			return -1;
		}
	};
	let token: CORSToken = match serde_json::from_str(&tokenJson) {
		Ok(value) => value,
		Err(e) => {
			setError(outError, e.to_string());
			return -1;
		}
	};
	return if token.verify(&keyString) { 1 } else { 0 };
}

/// Rewrite absolute http(s) URLs in `input` to signed CORS proxy URLs.
/// On success returns a newly allocated buffer and writes its length to `outLen`.
/// Caller frees with `ytfBytesFree`.
#[unsafe(no_mangle)]
pub extern "C" fn ytfRewriteUrls(
	input: *const u8,
	inputLen: usize,
	baseUrl: *const c_char,
	keyString: *const c_char,
	outLen: *mut usize,
	outError: *mut *mut c_char
) -> *mut u8 {
	clearError(outError);
	if input.is_null() {
		setError(outError, "input is null");
		return ptr::null_mut();
	}
	let input = unsafe { std::slice::from_raw_parts(input, inputLen) };
	let baseUrl = match cStrToString(baseUrl) {
		Ok(value) => value,
		Err(e) => {
			setError(outError, e);
			return ptr::null_mut();
		}
	};
	let keyString = match cStrToString(keyString) {
		Ok(value) => value,
		Err(e) => {
			setError(outError, e);
			return ptr::null_mut();
		}
	};
	match rewriteUrls(input, &baseUrl, &keyString) {
		Ok(value) => return returnBytes(value, outLen, outError),
		Err(e) => {
			setError(outError, e.message);
			return ptr::null_mut();
		}
	}
}

/// Return the default channel avatar CORS URL. Caller frees with `ytfStringFree`.
/// If `raw` is true, returns the raw upstream avatar URL instead of a signed /api/v1/cors/ URL.
#[unsafe(no_mangle)]
pub extern "C" fn ytfDefaultChannelAvatarUrl(
	keyString: *const c_char,
	raw: bool,
	outError: *mut *mut c_char
) -> *mut c_char {
	clearError(outError);
	if raw {
		return returnString(defaultAvatar.to_string(), outError);
	}
	let keyString = match cStrToString(keyString) {
		Ok(value) => value,
		Err(e) => {
			setError(outError, e);
			return ptr::null_mut();
		}
	};
	match generateCorsUrl(defaultAvatar.to_string(), &keyString, false, false) {
		Ok(value) => return returnString(value, outError),
		Err(e) => {
			setError(outError, e.message);
			return ptr::null_mut();
		}
	}
}

/// Returns the last status category for an `ApiError` kind as an integer (see `YtfStatus`).
/// Provided so C callers can map errors if they construct their own handling; most FFI
/// functions report the message via `outError`.
#[unsafe(no_mangle)]
pub extern "C" fn ytfStatusCodeFromName(name: *const c_char) -> i32 {
	let name = match cStrToString(name) {
		Ok(value) => value,
		Err(_) => return YtfStatus::NullPointer as i32
	};
	return match name.as_str() {
		"BadRequest" => YtfStatus::BadRequest as i32,
		"ServiceUnavailable" => YtfStatus::ServiceUnavailable as i32,
		"BadGateway" => YtfStatus::BadGateway as i32,
		"Internal" => YtfStatus::Internal as i32,
		_ => -1
	};
}
