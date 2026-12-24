/*
NOTES FOR AGENTS:
Use tabs not spaces
Use camelCase not snake_case
Do not remove routes from the api docs at /api unless you are removing a route (if a route is not implemented but in the docs keep it there for refrence when implementing)
Comment non obvious stuff for people who do not know the more advanced stuff about a certan library
The API is a subset of https://raw.githubusercontent.com/vrandomstuff/safe-yt-viewer/refs/heads/master/API.md since that is what i am familler with since i made it
 */

/*
TODO: (in order of most importent to least importent)
- Finish web frontend
- SponsorBlock integration
- Optional DeArrow integration
- Access-Control-Allow-Origin: * on every endpoint
 */
#![allow(nonstandard_style)]
#![allow(unused_parens)]
#[macro_use]
extern crate rocket;

// `build.rs` generates this file in OUT_DIR from `web/dist/`. It contains one
// `#[get]` handler per frontend file plus `fileRoutes()`, which returns all of
// them as a `Vec<rocket::Route>` so they can be mounted in one call.
mod webAssets {
	include!(concat!(env!("OUT_DIR"), "/webAssets.rs"));
}

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use moka::future::Cache;
use reqwest::{
	Client,
	header::{ACCEPT_LANGUAGE, HeaderMap, HeaderValue, USER_AGENT}
};
use rocket::fairing::AdHoc;
use rocket::http::Status;
use rocket::request::Request;
use rocket::response::{Responder, Response};
use std::io::Cursor;
use std::time::{Duration, Instant};
use tokio::sync::OnceCell;
use ytf_core::cors::{CORSToken, generateCorsUrl, proxySkippedHeaders, rewriteUrls};
use ytf_core::hls::{M3u8, getM3u8};
use ytf_core::wrappers::{Channel, Video, VideoV1, defaultChannelAvatarUrl, getChannelMetadata, videoToVideoV1, ytSearch};
use ytf_core::{ApiError, ErrorKind, Innertube};

// Global Innertube client container
static innertubeCache: OnceCell<Innertube> = OnceCell::const_new();
// In-memory cache for search results (expires after 1 hour, max 5000 entries).
// Stores the flattened `Video` shape so a cache hit can be serialized directly.
type SearchCache = Cache<(String, u64), Vec<Video>>;
// In-memory cache for search continuation tokens (expires after 1 hour, max 5000 entries).
// Keyed by (query, page) for the page that produced the token; value fetches page+1.
type SearchTokenCache = Cache<(String, u64), String>;
// TTL: 1 day, Max: 5000
type ChannelCache = Cache<String, Channel>;
// TTL: 20 minutes, No max
type M3u8Cache = Cache<String, M3u8>;

fn toRocketError(error: ApiError) -> (Status, String) {
	let status = match error.kind {
		ErrorKind::BadRequest => Status::BadRequest,
		ErrorKind::ServiceUnavailable => Status::ServiceUnavailable,
		ErrorKind::BadGateway => Status::BadGateway,
		ErrorKind::Internal => Status::InternalServerError
	};

	return (status, error.message);
}

pub async fn innertube() -> Result<&'static Innertube, String> {
	innertubeCache
		.get_or_try_init(|| async {
			let result = Innertube::new().await.map_err(|e| e.to_string());

			return result;
		})
		.await
}

#[get("/channelMetadata?<channelId>")]
async fn apiGetChannelMetadata(
	channelId: String,
	cache: &rocket::State<ChannelCache>,
	keyString: &rocket::State<String>
) -> Result<String, (Status, String)> {
	let yt = innertube().await.map_err(|e| (Status::ServiceUnavailable, e))?;
	// Upstream/YouTube failures are reported as 503 instead of panicking; only a
	// serialization bug can produce a 500.
	let channel = getChannelMetadata(yt, channelId, cache.inner(), keyString.inner(), false)
		.await
		.map_err(toRocketError)?;
	return serde_json::to_string(&channel).map_err(|e| (Status::InternalServerError, e.to_string()));
}

// API
#[get("/search?<q>&<page>")]
async fn apiSearch(
	q: String,
	page: u64,
	cache: &rocket::State<SearchCache>,
	tokenCache: &rocket::State<SearchTokenCache>,
	keyString: &rocket::State<String>
) -> Result<String, (Status, String)> {
	if page > 20 {
		return Err((Status::BadRequest, format!("page must be 1-20, got {}", page)));
	}

	let yt = innertube().await.map_err(|e| (Status::ServiceUnavailable, e))?;
	let videos = ytSearch(yt, q, page, cache.inner(), tokenCache.inner(), keyString.inner(), false).await.map_err(toRocketError)?;

	return serde_json::to_string(&videos).map_err(|e| (Status::InternalServerError, e.to_string()));
}

// v1 of `/search`. The breaking change that bumped the API to v2 was dropping
// `channelAvatar`, so this wrapper re-adds it to the response: the field now
// always carries the signed placeholder avatar, because search stopped doing a
// per-hit channel lookup (see `defaultChannelAvatarUrl`). Everything else,
// including the page cap, matches v2.
#[get("/search?<q>&<page>")]
async fn apiSearchV1(
	q: String,
	page: u64,
	cache: &rocket::State<SearchCache>,
	tokenCache: &rocket::State<SearchTokenCache>,
	keyString: &rocket::State<String>
) -> Result<String, (Status, String)> {
	if page > 20 {
		return Err((Status::BadRequest, format!("page must be 1-20, got {}", page)));
	}

	let yt = innertube().await.map_err(|e| (Status::ServiceUnavailable, e))?;
	let videos = ytSearch(yt, q, page, cache.inner(), tokenCache.inner(), keyString.inner(), false).await.map_err(toRocketError)?;
	// The token is the same for every hit, so sign it once and clone it in.
	let channelAvatar = defaultChannelAvatarUrl(keyString.inner(), false).map_err(toRocketError)?;
	let videosV1: Vec<VideoV1> = videos.into_iter().map(|video| videoToVideoV1(video, channelAvatar.clone())).collect();

	return serde_json::to_string(&videosV1).map_err(|e| (Status::InternalServerError, e.to_string()));
}

// Prefix for URLs that leave this server (the HLS playlist). A browser resolves
// playlist-relative URIs against the playlist URL, but VLC and other non-browser
// players do not, so the renditions have to be absolute. `Request::uri()` only
// carries path and query, so the authority comes from the `Host` header and the
// scheme from `X-Forwarded-Proto` (set when a reverse proxy terminates TLS) or
// from Rocket's own TLS config when Rocket terminates it.
struct BaseUrl(String);

#[rocket::async_trait]
impl<'r> rocket::request::FromRequest<'r> for BaseUrl {
	type Error = std::convert::Infallible;

	async fn from_request(req: &'r rocket::Request<'_>) -> rocket::request::Outcome<Self, Self::Error> {
		let scheme = req
			.headers()
			.get_one("X-Forwarded-Proto")
			// Proxies may append to the header, but the left-most value describes
			// the client-facing hop.
			.and_then(|proto| proto.split(',').next())
			.map(str::trim)
			.filter(|proto| *proto == "http" || *proto == "https")
			.unwrap_or(if req.rocket().config().tls_enabled() { "https" } else { "http" });

		// HTTP/1.1 clients always send `Host`; the config fallback only covers
		// hand-written requests that omit it.
		let host = match req.host() {
			Some(host) => host.to_string(),
			None => format!("{}:{}", req.rocket().config().address, req.rocket().config().port)
		};

		rocket::request::Outcome::Success(BaseUrl(format!("{}://{}", scheme, host)))
	}
}

#[get("/m3u8/<videoId>")]
async fn apiGetM3u8(
	videoId: &str,
	keyString: &rocket::State<String>,
	cache: &rocket::State<M3u8Cache>,
	baseUrl: BaseUrl
) -> Result<String, (Status, String)> {
	// Cache the parsed renditions, not the signed playlist: the tokens carry an
	// expiry, so building them per request keeps a cached entry valid for its
	// whole 20-minute TTL.
	let m3u8: M3u8 = match cache.get(videoId).await {
		Some(cached) => cached,
		None => {
			let yt = innertube().await.map_err(|e| (Status::ServiceUnavailable, e))?;
			let fetched = getM3u8(yt, videoId).await.map_err(toRocketError)?;
			cache.insert(videoId.to_string(), fetched.clone()).await;
			fetched
		}
	};

	// `generateCorsUrl` returns a root-relative path (`/api/v1/cors/<token>`), so
	// prepending the base URL is enough; adding a separator would double the slash.
	// The renditions are HLS *media* playlists, whose segment URIs are relative
	// to the googlevideo URL, so mark them for body rewriting in corsProxy.
	let audioUrl = format!(
		"{}{}",
		baseUrl.0,
		generateCorsUrl(m3u8.audio, keyString.inner(), true, false).map_err(toRocketError)?
	);
	let videoUrl = format!(
		"{}{}",
		baseUrl.0,
		generateCorsUrl(m3u8.video, keyString.inner(), true, false).map_err(toRocketError)?
	);

	return Ok(format!(
		"#EXTM3U\n#EXT-X-VERSION:4\n#VIDEO_TITLE:{}\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",NAME=\"Audio\",DEFAULT=YES,AUTOSELECT=YES,URI=\"{}\"\n#EXT-X-STREAM-INF:BANDWIDTH={},RESOLUTION={},AUDIO=\"audio\"\n{}",
		m3u8.title, audioUrl, m3u8.videoBandwidth, m3u8.videoRes, videoUrl
	));
}

// Rocket's built-in responders for `Vec<u8>` / `(Status, T)` have no slot for
// extra headers, and `/cors/<token>` needs to echo the upstream ones, so the
// body, headers and upstream status travel together here and become a `Response`
// in `respond_to`.
struct CorsProxyResponse {
	status: Status,
	body: Vec<u8>,
	headers: Vec<(String, String)>
}

impl<'r> Responder<'r, 'static> for CorsProxyResponse {
	fn respond_to(
		self,
		_request: &'r Request<'_>
	) -> rocket::response::Result<'static> {
		let mut response = Response::new();

		// Forward the upstream status verbatim. Using `set_status` here means a
		// 404/500 from YouTube reaches the browser as a 404/500 instead of a 200
		// carrying an error page, so `<img>`/hls.js can react to it.
		response.set_status(self.status);

		for (name, value) in self.headers {
			// `adjoin_raw_header` adds rather than replaces, so repeated upstream
			// headers (several `cache-control` values, for instance) all survive.
			// Owned `String`s satisfy `Into<Cow<'r, str>>` for any `'r`, so no
			// `&'static` data is needed to build headers whose names are only known
			// at runtime.
			response.adjoin_raw_header(name, value);
		}

		// `set_sized_body` also makes Rocket emit `Content-Length` for us, which is
		// why an upstream `content-length` must never be copied through.
		response.set_sized_body(self.body.len(), Cursor::new(self.body));

		return Ok(response);
	}
}

// `rewriteUrls` and `proxySkippedHeaders` live in `ytf-core::cors` so the iOS
// library and this server share the same CORS/token behavior.

#[get("/cors/<token>")]
async fn corsProxy(
	token: &str,
	keyString: &rocket::State<String>,
	baseUrl: BaseUrl
) -> Result<CorsProxyResponse, (Status, String)> {
	let decodedTokenAsBytes: Vec<u8> = URL_SAFE_NO_PAD.decode(&token).map_err(|e| (Status::BadRequest, e.to_string()))?;
	let decodedToken: String = String::from_utf8(decodedTokenAsBytes).map_err(|e| (Status::BadRequest, e.to_string()))?;
	let corsToken: CORSToken = serde_json::from_str(&decodedToken).map_err(|e| (Status::BadRequest, e.to_string()))?;

	if (!corsToken.verify(keyString.inner())) {
		return Err((Status::Unauthorized, "The CORSToken has expired or is not valid".to_string()));
	}

	let mut headers = HeaderMap::new();

	headers.insert(
		USER_AGENT,
		HeaderValue::from_static("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/156.0.0.0 Safari/537.36")
	);

	headers.insert(ACCEPT_LANGUAGE, HeaderValue::from_static("en-US,en;q=0.9"));

	headers.insert(
		"sec-ch-ua",
		HeaderValue::from_static(
			"\"Google Chrome\";v=\"156\", \
			 \"Chromium\";v=\"156\", \
			 \"Not_A Brand\";v=\"8\""
		)
	);

	headers.insert("sec-ch-ua-mobile", HeaderValue::from_static("?0"));

	headers.insert("sec-ch-ua-platform", HeaderValue::from_static("\"Windows\""));

	let client = Client::builder()
		.default_headers(headers)
		.build()
		.map_err(|e| (Status::InternalServerError, e.to_string()))?;

	// `build()` returns a `Result`, so it needs `?` above; `send()`/`bytes()`
	// are both fallible upstream calls, hence the `map_err` on each.
	let response = client
		.get(corsToken.url) // already verified
		.send()
		.await
		.map_err(|e| (Status::BadGateway, e.to_string()))?;

	// Read the status before `bytes()` consumes the response. `Status::new` takes
	// any code (non-standard ones get a class-based reason phrase) and reqwest only
	// ever yields 100..=599, so the upstream code always maps to something sendable.
	let upstreamStatus = Status::new(response.status().as_u16());

	// Copy the upstream headers before `bytes()` consumes the response. Each
	// value is copied on its own because `HeaderMap::iter` yields one item per
	// value, which keeps repeated header names (several `cache-control` values,
	// for instance) intact.
	let mut responseHeaders: Vec<(String, String)> = response
		.headers()
		.iter()
		.filter(|(name, _)| !proxySkippedHeaders.contains(&name.as_str()))
		.filter_map(|(name, value)| {
			// Header values are ASCII by definition; skip a non-ASCII one rather
			// than failing the whole response over a single odd header.
			return value.to_str().ok().map(|value| (name.as_str().to_string(), value.to_string()));
		})
		.collect();

	if (!responseHeaders.iter().any(|(name, _)| name == "content-type")) {
		// The old `Vec<u8>` responder always answered with `application/octet-stream`,
		// so keep an equivalent fallback when the upstream sends no content type.
		responseHeaders.push(("content-type".to_string(), "application/octet-stream".to_string()));
	}

	let mut body = response
		.bytes()
		.await
		.map(|body| body.to_vec())
		.map_err(|e| (Status::BadGateway, e.to_string()))?;

	if (corsToken.rewriteResponseContent) {
		body = rewriteUrls(&body, &baseUrl.0, keyString.inner()).map_err(toRocketError)?;
	}

	return Ok(CorsProxyResponse {
		status: upstreamStatus,
		body,
		headers: responseHeaders
	});
}

// debug endpoints
#[get("/debugGetVideoCache")]
fn debugGetVideoCache(cache: &rocket::State<SearchCache>) -> Result<String, (Status, String)> {
	#[cfg(debug_assertions)]
	{
		let contents: Vec<Video> = cache.iter().flat_map(|(_key, videos)| videos).collect();

		return serde_json::to_string(&contents).map_err(|e| (Status::InternalServerError, e.to_string()));
	}
	#[cfg(not(debug_assertions))]
	{
		let _ = cache;
		return Ok("Only in debug mode".to_string());
	}
}

#[get("/debugGetSearchTokenCache")]
fn debugGetSearchTokenCache(cache: &rocket::State<SearchTokenCache>) -> Result<String, (Status, String)> {
	#[cfg(debug_assertions)]
	{
		let contents: Vec<serde_json::Value> = cache
			.iter()
			.map(|(key, token)| serde_json::json!({"query": key.0, "page": key.1, "token": token}))
			.collect();

		return serde_json::to_string(&contents).map_err(|e| (Status::InternalServerError, e.to_string()));
	}
	#[cfg(not(debug_assertions))]
	{
		let _ = cache;
		return Ok("Only in debug mode".to_string());
	}
}

#[get("/debugGetChannelCache")]
fn debugGetChannelCache(cache: &rocket::State<ChannelCache>) -> Result<String, (Status, String)> {
	#[cfg(debug_assertions)]
	{
		let contents: Vec<_> = cache.iter().map(|(_key, channel)| channel).collect();

		return serde_json::to_string(&contents).map_err(|e| (Status::InternalServerError, e.to_string()));
	}
	#[cfg(not(debug_assertions))]
	{
		let _ = cache;
		return Ok("Only in debug mode".to_string());
	}
}

#[get("/debugGenerateCorsToken?<toSign>")]
fn debugGenerateCorsToken(
	toSign: String,
	keyString: &rocket::State<String>
) -> Result<String, (Status, String)> {
	#[cfg(debug_assertions)]
	{
		let token = CORSToken::new(toSign, keyString.inner(), false).map_err(toRocketError)?;
		return serde_json::to_string(&token).map_err(|e| (Status::InternalServerError, e.to_string()));
	}
	#[cfg(not(debug_assertions))]
	{
		let _ = keyString;
		let _ = toSign;
		return Ok("Only in debug mode".to_string());
	}
}

#[get("/")]
fn apiIndex() -> &'static str {
	"
/api/v2/m3u8/<video> - Get m3u8 master playlist for a video. Also carries a non-standard #VIDEO_TITLE:<title> comment line (ignored by normal players) so the web player can show the title.
/api/v2/cors/<token> - CORS proxy, token is a base64 encoded json object see the CORSToken struct. The upstream body, status code and response headers are returned (headers minus hop-by-hop, CORS, cookie, caching-policy and browser-policy ones, see proxySkippedHeaders). Only proxy-level failures use this server's own codes (400 bad token, 401 expired/bad signature, 502 upstream transport error).
/api/v2/search?q=<search query>&page=(page 1-20) - Get array of videos for a search query.
/api/v1/search?q=<search query>&page=(page 1-20) - Same as /api/v2/search, but every Video also carries channelAvatar (signed /api/v1/cors/<token> URL of the default avatar, since search no longer looks channels up).
/api/v2/channelMetadata?channelId=<channel id> - Get channel metadata for channelId
/api/v2/debugGetVideoCache - Get the contents of the video cache DEBUG MODE ONLY
/api/v2/debugGetSearchTokenCache - Get the contents of the search continuation token cache DEBUG MODE ONLY
/api/v2/debugGetChannelCache - Get the contents of the channel cache DEBUG MODE ONLY

Structs that are given in responses:

#[derive(Serialize, Deserialize, Debug, Clone)]
struct Video {
	id: String,
	thumbnail: String,
	channel: String,
	channelName: String,
	title: String
} // /api/v1/search additionally returns channelAvatar: String
#[derive(Serialize, Deserialize, Debug, Clone)]
struct Channel {
	id: String,
	name: String,
	avatar: Option<String>,
	description: Option<String>,
	banner: Option<String>
}
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct CORSToken {
	pub url: String,
	pub signature: String,
	pub exp: u64,
	pub rewriteResponseContent: bool
}
	"
}

struct UserAgent(String);

#[rocket::async_trait]
impl<'r> rocket::request::FromRequest<'r> for UserAgent {
	type Error = std::convert::Infallible;

	async fn from_request(req: &'r rocket::Request<'_>) -> rocket::request::Outcome<Self, Self::Error> {
		let agent = req.headers().get_one("User-Agent").unwrap_or("Unknown").to_string();
		rocket::request::Outcome::Success(UserAgent(agent))
	}
}

#[get("/health")]
fn health(userAgent: UserAgent) -> Result<&'static str, Status> {
	if (userAgent.0.contains("opencode")) {
		// here to prevent opencode from probing this server for ai models,
		// if i just returned Ok it would then request /v1/models and fill up the log with 404 errors,
		// but this route could be useful in some deployments.
		return Err(Status::Forbidden);
	}
	return Ok("OK");
}
#[launch]
fn rocket() -> _ {
	let searchCache: SearchCache = Cache::builder().time_to_live(Duration::from_hours(1)).max_capacity(5000).build();
	let searchTokenCache: SearchTokenCache = Cache::builder().time_to_live(Duration::from_hours(1)).max_capacity(5000).build();
	let channelCache: ChannelCache = Cache::builder().max_capacity(5000).time_to_live(Duration::from_hours(24)).build();
	let m3u8Cache: M3u8Cache = Cache::builder().time_to_live(Duration::from_mins(20)).build();
	let mut keyBytes = [0u8; 32];

	getrandom::fill(&mut keyBytes).unwrap();

	let keyString = hex::encode(keyBytes);

	rocket::build()
		.manage(searchCache)
		.manage(searchTokenCache)
		.manage(channelCache)
		.manage(m3u8Cache)
		.manage(keyString)
		.attach(AdHoc::on_ignite("Innertube Warmup", |rocket| {
			Box::pin(async move {
				let start = Instant::now();
				let _ = innertube().await;
				eprintln!("[STARTUP] Innertube pre-warmed in {:?}", start.elapsed());
				rocket
			})
		}))
		.mount("/", webAssets::fileRoutes())
		.mount("/", routes![health])
		.mount(
			"/api/v1",
			routes![
				apiIndex,
				apiSearchV1,
				apiGetChannelMetadata,
				corsProxy,
				apiGetM3u8,
				debugGetVideoCache,
				debugGetSearchTokenCache,
				debugGetChannelCache,
				debugGenerateCorsToken
			]
		)
		.mount(
			"/api/v2",
			routes![
				apiIndex,
				apiSearch,
				apiGetChannelMetadata,
				corsProxy,
				apiGetM3u8,
				debugGetVideoCache,
				debugGetSearchTokenCache,
				debugGetChannelCache,
				debugGenerateCorsToken
			]
		)
} // increment the v number when making breaking changes in a clone of this line and add wrappers for the old versions to work
