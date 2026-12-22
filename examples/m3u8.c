#include "ytfCore.h"
#include <stdio.h>

#define FLAG_IMPLEMENTATION
#include "flag.h"

int main(int argc, char **argv) {
	char *err = NULL;
	bool *help = flag_bool("-help", false, "Print this help");
	char **id = flag_str("-id", NULL, "Video ID");

	if (!flag_parse(argc, argv)) {
		flag_print_options(stderr);
		flag_print_error(stderr);
		return 1;
	}

	if (*help) {
		flag_print_options(stdout);
		return 0;
	}
	
	if (*id == NULL) {
		fprintf(stderr, "Error: You must supply the video id.\n");
		flag_print_options(stdout);
		return 1;
	}
	
	YtfContext *ctx = ytfContextNew(NULL, &err);
	if (!ctx) {
		fprintf(stderr, "Failed to initalize context: %s\n", err ? err : "(unknown)");
		ytfStringFree(err);
		return 1;
	}
	err = NULL;
	
	char *results = ytfGetM3u8Playlist(ctx, *id, "", true, &err);
	if (!results) {
		fprintf(stderr, "Failed to get m3u8 data: %s\n", err ? err : "(unknown)");
		ytfStringFree(err);
		ytfContextFree(ctx);
		return 1;
	}

	printf("%s\n", results);
	ytfStringFree(results);

	ytfContextFree(ctx);	
	return 0;
}
