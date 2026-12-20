#ifndef YTF_CORE_H
#define YTF_CORE_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/*
 * Memory/ownership:
 * - Returned `char*` values are NUL-terminated strings allocated by this library.
 *   Free them with `ytfStringFree`.
 * - `ytfRewriteUrls` returns a byte buffer allocated by this library and writes its
 *   length to `*outLen`; free it with `ytfBytesFree(ptr, len)`.
 * - `outError` is an optional out-parameter. Pass NULL to ignore it, or pass the
 *   address of a `char*` initialized to NULL. On failure the library allocates an
 *   error message and stores it in `*outError`; free it with `ytfStringFree`. The
 *   caller never allocates error buffers.
 */

/* Opaque context owning the Tokio runtime, Innertube client, caches, and signing key. */
typedef struct YtfContext YtfContext;

typedef enum YtfStatus {
	YTF_STATUS_OK = 0,
	YTF_STATUS_BAD_REQUEST = 1,
	YTF_STATUS_SERVICE_UNAVAILABLE = 2,
	YTF_STATUS_BAD_GATEWAY = 3,
	YTF_STATUS_INTERNAL = 4,
	YTF_STATUS_NULL_POINTER = 5
} YtfStatus;

/*
 * Create a new context.
 * `keyString` is a hex string used to sign CORS tokens. If NULL or empty, a random
 * 32-byte key is generated.
 * Returns NULL on failure and writes a message to `*outError` when `outError` is not NULL.
 */
YtfContext* ytfContextNew(const char* keyString, char** outError);

/* Free a context created by `ytfContextNew`. */
void ytfContextFree(YtfContext* ctx);

/* Free a string returned by this library. */
void ytfStringFree(char* s);

/* Free a byte buffer returned by `ytfRewriteUrls`. */
void ytfBytesFree(uint8_t* ptrValue, size_t len);

/*
 * Search YouTube.
 * Returns a JSON array of Video objects (`id`, `thumbnail`, `channel`, `channelName`, `title`).
 * If `rawUrls` is true, thumbnail/channel URLs are returned as raw upstream URLs instead of signed /api/v1/cors/ URLs.
 * Caller frees the returned string with `ytfStringFree`.
 */
char* ytfSearch(YtfContext* ctx, const char* query, uint64_t page, bool rawUrls, char** outError);

/*
 * Get channel metadata.
 * Returns a JSON Channel object (`id`, `name`, `avatar`, `description`, `banner`).
 * If `rawUrls` is true, avatar/banner URLs are returned as raw upstream URLs instead of signed /api/v1/cors/ URLs.
 * Caller frees the returned string with `ytfStringFree`.
 */
char* ytfChannelMetadata(YtfContext* ctx, const char* channelId, bool rawUrls, char** outError);

/*
 * Get m3u8 rendition info.
 * Returns a JSON object with `title`, `audio`, `video`, `videoRes`, `videoBandwidth`.
 * Caller frees the returned string with `ytfStringFree`.
 */
char* ytfGetM3u8(YtfContext* ctx, const char* videoId, char** outError);

/*
 * Get a rendered HLS master playlist for a video.
 * `baseUrl` should be the server origin (e.g. "https://example.com") and is prepended
 * to signed /api/v1/cors/ URLs.
 * If `rawUrls` is true, the raw media URLs are returned instead of signed /api/v1/cors/ URLs.
 * Caller frees the returned string with `ytfStringFree`.
 */
char* ytfGetM3u8Playlist(YtfContext* ctx, const char* videoId, const char* baseUrl, bool rawUrls, char** outError);

/*
 * Generate a signed CORS proxy URL path (`/api/v1/cors/<token>`).
 * If `raw` is true, returns `url` unchanged.
 * Caller frees the returned string with `ytfStringFree`.
 */
char* ytfGenerateCorsUrl(const char* url, const char* keyString, bool rewriteContent, bool raw, char** outError);

/*
 * Create a signed CORS token as JSON.
 * Caller frees the returned string with `ytfStringFree`.
 */
char* ytfCorsTokenNew(const char* url, const char* keyString, bool rewriteContent, char** outError);

/*
 * Verify a CORS token JSON string.
 * Returns 1 if valid, 0 if invalid/expired, -1 on error.
 */
int32_t ytfCorsTokenVerify(const char* tokenJson, const char* keyString, char** outError);

/*
 * Rewrite absolute http(s) URLs in `input` to signed CORS proxy URLs.
 * On success returns a newly allocated buffer and writes its length to `*outLen`.
 * Caller frees the returned buffer with `ytfBytesFree`.
 */
uint8_t* ytfRewriteUrls(const uint8_t* input, size_t inputLen, const char* baseUrl, const char* keyString, size_t* outLen, char** outError);

/*
 * Return the default channel avatar CORS URL.
 * If `raw` is true, returns the raw upstream avatar URL instead of a signed /api/v1/cors/ URL.
 * Caller frees the returned string with `ytfStringFree`.
 */
char* ytfDefaultChannelAvatarUrl(const char* keyString, bool raw, char** outError);

/* Map a status name ("BadRequest", "ServiceUnavailable", "BadGateway", "Internal") to a YtfStatus code; returns -1 for unknown names, or YTF_STATUS_NULL_POINTER when `name` is NULL. */
int32_t ytfStatusCodeFromName(const char* name);

#ifdef __cplusplus
}
#endif

#endif /* YTF_CORE_H */
