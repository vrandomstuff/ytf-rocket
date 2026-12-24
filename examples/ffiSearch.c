#include "ytfCore.h"
#include <stdio.h>

#define FLAG_IMPLEMENTATION
#include "flag.h"

int main(int argc, char **argv) {
	char *err = NULL;
	// flag.h sets paramaters to -<param name> not --<param name> so i need to have - at the start of the name to use --
	bool *help = flag_bool("-help", false, "Print this help");
	char **searchQuery = flag_str("-search", NULL, "Search query");
	uint64_t *page = flag_uint64("-page", 1, "Search page");

	if (!flag_parse(argc, argv)) {
		flag_print_options(stderr);
		flag_print_error(stderr);
		return 1;
	}

	if (*help) {
		flag_print_options(stdout);
		return 0;
	}
	
	if (*searchQuery == NULL) {
		fprintf(stderr, "Error: You must supply the search query.\n");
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
	
	char *results = ytfSearch(ctx, *searchQuery, *page, true, &err);
	if (!results) {
		fprintf(stderr, "Failed to search: %s\n", err ? err : "(unknown)");
		ytfStringFree(err);
		ytfContextFree(ctx);
		return 1;
	}

	printf("%s\n", results);
	ytfStringFree(results);

	ytfContextFree(ctx);	
	return 0;
}
