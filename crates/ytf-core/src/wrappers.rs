use crate::ApiError;
use crate::cors::{defaultAvatar, generateCorsUrl};
use innertube_rs::{Innertube, SearchResultItem, SearchVideoItem};
use moka::future::Cache;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Video {
	pub id: String,
	pub thumbnail: String,
	pub channel: String,
	pub channelName: String,
	pub title: String
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Channel {
	pub id: String,
	pub name: String,
	pub avatar: Option<String>,
	pub description: Option<String>,
	pub banner: Option<String>
}

// Shape of a `/api/v1/search` entry. `/api/v2/search` returns `Video`, which no
// longer carries `channelAvatar`, so v1 keeps its own struct: that is what lets
// the v1 response stay stable while the v2 shape changes.
#[derive(Serialize, Debug, Clone)]
pub struct VideoV1 {
	pub id: String,
	pub thumbnail: String,
	pub channel: String,
	pub channelAvatar: String,
	pub channelName: String,
	pub title: String
}

// Signed URL for the placeholder avatar. Built once per response and cloned into
// every hit, since the token is identical for all of them.
pub fn defaultChannelAvatarUrl(
	keyString: &str,
	raw: bool
) -> Result<String, ApiError> {
	return generateCorsUrl(defaultAvatar.to_string(), keyString, false, raw);
}

// Widens a v2 `Video` into the v1 shape. `channelAvatar` is passed in so the
// caller can sign it once for the whole response.
pub fn videoToVideoV1(
	video: Video,
	channelAvatar: String
) -> VideoV1 {
	return VideoV1 {
		id: video.id,
		thumbnail: video.thumbnail,
		channel: video.channel,
		channelAvatar: channelAvatar,
		channelName: video.channelName,
		title: video.title
	};
}

pub async fn getChannelMetadata(
	yt: &Innertube,
	channelId: String,
	cache: &Cache<String, Channel>,
	keyString: &str,
	raw: bool
) -> Result<Channel, ApiError> {
	if let Some(cachedResults) = cache.get(&channelId).await {
		return Ok(cachedResults);
	}

	let about = yt
		.get_channel_about(&channelId)
		.await
		.map_err(|e| ApiError::serviceUnavailable(e.to_string()))?;
	// `transpose` turns `Option<Result<T, E>>` into `Result<Option<T>, E>` so a
	// missing banner/avatar stays `None` while a failing token encode propagates.
	let banner = about.banner.map(|url| generateCorsUrl(url, keyString, false, raw)).transpose()?;
	let avatar = about.avatar.map(|url| generateCorsUrl(url, keyString, false, raw)).transpose()?;
	let channel = Channel {
		id: about.channel_id,
		name: about.title,
		avatar: avatar,
		description: about.description,
		banner: banner
	};
	cache.insert(channelId, channel.clone()).await;

	return Ok(channel);
}

// Flattens one innertube search hit into the `Video` shape the API/frontend will
// return. `SearchResultItem` is an enum (video/channel/playlist), so callers match
// on `SearchResultItem::Video` and pass the inner `SearchVideoItem` in here.
// Sync now that the per-hit channel lookup is gone; the only fallible step left
// is signing the thumbnail URL.
pub fn searchVideoItemToVideo(
	item: &SearchVideoItem,
	keyString: &str,
	raw: bool
) -> Result<Video, ApiError> {
	// YouTube lists thumbnails smallest-to-largest, but pick the largest explicitly
	// so the order of `thumbnails` can't silently degrade the image quality.
	let thumbnail = item
		.thumbnails
		.iter()
		.max_by_key(|thumb| thumb.width.saturating_mul(thumb.height))
		.map(|thumb| thumb.url.clone())
		.unwrap_or_default();
	let thumbnailUrl = generateCorsUrl(thumbnail, keyString, false, raw)?;
	// `channel_id` can be empty for odd result types, so avoid emitting a bare URL.
	let channel = if item.channel_id.is_empty() { String::new() } else { item.channel_id.clone() };

	return Ok(Video {
		id: item.video_id.clone(),
		thumbnail: thumbnailUrl,
		channel: channel,
		channelName: item.author.clone(),
		title: item.title.clone()
	});
}

pub async fn ytSearch(
	yt: &Innertube,
	q: String,
	page: u64,
	cache: &Cache<(String, u64), Vec<Video>>,
	tokenCache: &Cache<(String, u64), String>,
	keyString: &str,
	raw: bool
) -> Result<Vec<Video>, ApiError> {
	// Cache key includes both query and page
	let cacheKey = (q.clone(), page);

	// Check cache
	if let Some(cachedResults) = cache.get(&cacheKey).await {
		return Ok(cachedResults);
	}

	// The cache stores `Video`s, so channels/playlists are dropped here. Taking a
	// slice keeps `resultPage` intact, since we still need its continuation token.
	let toVideos = async |items: &[SearchResultItem]| -> Result<Vec<Video>, ApiError> {
		let mut videos = Vec::new();
		for item in items {
			if let SearchResultItem::Video(video) = item {
				videos.push(searchVideoItemToVideo(video, keyString, raw)?);
			}
		}
		return Ok(videos);
	};

	// Resume from the latest cached continuation token before the requested page.
	// A token stored at (q, n) was returned by page n and fetches page n+1.
	let mut startPage: u64 = 1;
	let mut startToken: Option<String> = None;
	for n in (1..page).rev() {
		if let Some(token) = tokenCache.get(&(q.clone(), n)).await {
			startPage = n + 1;
			startToken = Some(token);
			break;
		}
	}

	let mut resultPage = match startToken.as_deref() {
		Some(token) => match yt.search(&q, Some(token)).await {
			Ok(pageResult) => pageResult,
			Err(_) => {
				// Cached continuation token is stale/invalid; drop it and restart from scratch.
				tokenCache.remove(&(q.clone(), startPage - 1)).await;
				startPage = 1;
				yt.search(&q, None).await.map_err(|e| ApiError::serviceUnavailable(e.to_string()))?
			}
		},
		None => yt.search(&q, None).await.map_err(|e| ApiError::serviceUnavailable(e.to_string()))?
	};

	// Cache the fetched page's videos. This includes page 1 during a scratch walk
	// and the resume-start page when jumping in via a cached continuation token.
	if startPage != page {
		cache.insert((q.clone(), startPage), toVideos.clone()(&resultPage.items).await?).await;
	}
	// Cache the continuation token for the fetched page so later requests can resume.
	if let Some(token) = resultPage.continuation_token.as_deref() {
		tokenCache.insert((q.clone(), startPage), token.to_string()).await;
	}

	// Walk the remaining pages, caching both videos and continuation tokens.
	for walkingPage in startPage..page {
		let Some(token) = resultPage.continuation_token.as_deref() else {
			break;
		};
		resultPage = yt.search(&q, Some(token)).await.map_err(|e| ApiError::serviceUnavailable(e.to_string()))?;
		cache.insert((q.clone(), walkingPage + 1), toVideos.clone()(&resultPage.items).await?).await;
		if let Some(nextToken) = resultPage.continuation_token.as_deref() {
			tokenCache.insert((q.clone(), walkingPage + 1), nextToken.to_string()).await;
		}
	}

	let videos = toVideos(&resultPage.items).await?;
	cache.insert(cacheKey, videos.clone()).await;

	return Ok(videos);
}
