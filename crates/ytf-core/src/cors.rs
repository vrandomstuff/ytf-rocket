use crate::ApiError;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use regex::bytes::Regex;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

// `Hmac` is generic over the digest, so alias the SHA-256 instantiation once.
type HmacSha256 = Hmac<Sha256>;

static URL_REGEX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^https?://\S+$").unwrap());

// `channelAvatar` used to come from a per-hit `get_channel_about` lookup, which
// made a cold search page many sequential upstream calls. Search no longer looks
// channels up (the real avatar is still available via `/channelMetadata`), so v1
// answers with the placeholder innertube resolves unknown channels to. It is a
// stable permalink, and it gets a plain CORS URL because it is not rewritten.
pub const defaultAvatar: &str = "https://yt3.googleusercontent.com/a/default-user=s100-c-k-c0x00ffffff-no-rj";

// Signed URL for the placeholder avatar. Built once per response and cloned into
// every hit, since the token is identical for all of them.
pub fn defaultChannelAvatarUrl(
	keyString: &str,
	raw: bool
) -> Result<String, ApiError> {
	return generateCorsUrl(defaultAvatar.to_string(), keyString, false, raw);
}

pub fn generateCorsUrl(
	url: String,
	keyString: &str,
	rewriteContent: bool,
	raw: bool
) -> Result<String, ApiError> {
	if raw {
		return Ok(url);
	}
	let urlCORSToken = CORSToken::new(url, keyString, rewriteContent)?;
	let urlTokenJson = serde_json::to_string(&urlCORSToken).map_err(|e| ApiError::internal(e.to_string()))?;
	let urlToken = URL_SAFE_NO_PAD.encode(urlTokenJson);
	return Ok(format!("/api/v1/cors/{}", urlToken));
}

pub fn rewriteUrls(
	input: &[u8],
	baseUrl: &str,
	keyString: &str
) -> Result<Vec<u8>, ApiError> {
	let mut result = Vec::with_capacity(input.len());
	let mut lastEnd = 0;

	for mat in URL_REGEX.find_iter(input) {
		result.extend_from_slice(&input[lastEnd..mat.start()]);

		let url = std::str::from_utf8(mat.as_bytes())
			.map_err(|e| ApiError::badRequest(e.to_string()))?
			.to_string();

		let rewritten = generateCorsUrl(url, keyString, false, false)?;

		result.extend_from_slice(baseUrl.as_bytes());
		result.extend_from_slice(rewritten.as_bytes());

		lastEnd = mat.end();
	}

	result.extend_from_slice(&input[lastEnd..]);

	Ok(result)
}

// Headers that must not be echoed back to the client. The upstream response
// describes YouTube's origin/connection, so forwarding these would either apply
// the wrong policy to *our* origin or make the browser reject the response:
// - `content-length` is recomputed by Rocket from the body we actually write,
// - the hop-by-hop headers describe the upstream TCP connection, not the response,
// - CORS/embedding headers are checked against our origin, not YouTube's, and an
//   upstream `access-control-allow-origin` can contradict our own CORS answers,
// - cookie headers would set/clear cookies for our origin,
// - HSTS/Alt-Svc/pinning/`clear-site-data` get remembered for our origin, so an
//   upstream one would silently change how the browser talks to us,
// - `x-content-type-options: nosniff` breaks loaded assets when the upstream sends
//   no `content-type` and the fallback below is `application/octet-stream`,
// - `vary`/`report-to`/`nel`/`link`/`refresh` change how our response is cached,
//   reported, preloaded or followed, and none of them describe the body,
// - `www-authenticate` is dropped because a login prompt for our origin makes no
//   sense: the proxy may return the upstream 401, but the credentials being asked
//   for are YouTube's, not ours.
// Deliberately *not* skipped: `content-type`, `content-encoding` (reqwest strips it
// when it decompresses), `content-range`/`accept-ranges` (needed for HLS seeking),
// `cache-control`/`etag`/`last-modified`/`expires` (the proxy sets no cache policy).
pub const proxySkippedHeaders: [&str; 45] = [
	"content-length",
	"transfer-encoding",
	"connection",
	"keep-alive",
	"proxy-connection",
	"upgrade",
	"te",
	"trailer",
	"proxy-authenticate",
	"proxy-authorization",
	"access-control-allow-origin",
	"access-control-allow-credentials",
	"access-control-allow-methods",
	"access-control-allow-headers",
	"access-control-expose-headers",
	"access-control-max-age",
	"timing-allow-origin",
	"cross-origin-embedder-policy",
	"cross-origin-opener-policy",
	"cross-origin-resource-policy",
	"vary",
	"set-cookie",
	"set-cookie2",
	"cookie",
	"strict-transport-security",
	"alt-svc",
	"public-key-pins",
	"public-key-pins-report-only",
	"expect-ct",
	"clear-site-data",
	"content-security-policy",
	"content-security-policy-report-only",
	"x-frame-options",
	"x-content-type-options",
	"x-xss-protection",
	"permissions-policy",
	"feature-policy",
	"referrer-policy",
	"origin-agent-cluster",
	"report-to",
	"reporting-endpoints",
	"nel",
	"www-authenticate",
	"link",
	"refresh"
];

// Fields are `pub` because callers read `url` and `exp` when handling
// `/cors/<token>`; the serialized JSON shape (and its signature) is unchanged.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct CORSToken {
	pub url: String,
	pub signature: String,
	pub exp: u64,
	pub rewriteResponseContent: bool
}

impl CORSToken {
	pub fn new(
		toSign: String,
		secret: &str,
		rewriteContent: bool
	) -> Result<CORSToken, ApiError> {
		let expiresAt = (SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() + 25 * 60 * 60 * 1000) as u64; // 25 hours
		let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).map_err(|e| ApiError::internal(e.to_string()))?;

		mac.update(toSign.as_bytes());
		mac.update(&[u8::from(rewriteContent)]);
		mac.update(&expiresAt.to_ne_bytes());
		let result = mac.finalize();

		let tag = result.into_bytes();

		return Ok(CORSToken {
			url: toSign,
			signature: hex::encode(tag),
			exp: expiresAt,
			rewriteResponseContent: rewriteContent
		});
	}

	pub fn verify(
		&self,
		secret: &str
	) -> bool {
		let now = (SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis()) as u64;
		if (now > self.exp) {
			return false;
		}

		let tag = hex::decode(self.signature.clone()).unwrap_or("invalid tag".as_bytes().to_vec());

		let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("Invalid key");

		// Must feed the MAC the exact same fields, in the same order, as `new`;
		// a missing one here makes every token fail verification.
		mac.update(self.url.as_bytes());
		mac.update(&[u8::from(self.rewriteResponseContent)]);
		mac.update(&self.exp.to_ne_bytes());

		return mac.verify_slice(&tag).is_ok();
	}
}
