/* Opt-in ABI-1 parsing, immutable adoption and process-family tests. */
#include <sys/ptrace.h>
#include <sys/resource.h>
#include <string.h>
#include "driver_test.h"

static void
refuse_label(const char *text, int expected)
{
	mac_t label;
	int result, error;

	CHECK(mac_from_text(&label, text) == 0);
	result = mac_set_proc(label);
	error = errno;
	mac_free(label);
	CHECK(result == -1 && error == expected);
}

static void
readback(const char *expected)
{
	mac_t label;
	char *text;

	CHECK(mac_prepare(&label, "gulag") == 0);
	CHECK(mac_get_proc(label) == 0);
	CHECK(mac_to_text(label, &text) == 0);
	CHECK(strcmp(text, expected) == 0);
	free(text);
	mac_free(label);
}

static void
immutable_label(int unused, int also_unused)
{
	static const char *invalid[] = {
		"gulag/restrict!v=2", "gulag/unrestricted",
		"gulag/restrict!v=1!w=/", "gulag/restrict!v=1!r=/",
		"gulag/restrict!v=1!net=deny!net=deny",
		"gulag/restrict!v=1!net=deny,gulag/restrict!v=1",
		"gulag/restrict!v=1,gulag/restrict!v=1!net=deny",
	};
	unsigned int i, repeat;

	(void)unused;
	(void)also_unused;
	/* Repeat failed parsing to exercise partial-label destruction. */
	for (repeat = 0; repeat < 64; repeat++)
		for (i = 0; i < sizeof(invalid) / sizeof(invalid[0]); i++) {
			refuse_label(invalid[i], EINVAL);
			readback("gulag/unrestricted");
		}
	adopt("gulag/restrict!v=1!net=deny");
	readback("gulag/restrict!v=1!net=deny");
	refuse_label("gulag/restrict!v=1", EPERM);
	refuse_label("gulag/restrict!v=1!net=deny", EPERM);
	readback("gulag/restrict!v=1!net=deny");
}

static void
process_family(int separate, int unused)
{
	pid_t child;
	char byte;
	int ready[2], release[2], status, priority;

	(void)unused;
	CHECK(pipe(ready) == 0 && pipe(release) == 0);
	if (!separate)
		adopt("gulag/restrict!v=1!net=deny");
	child = fork();
	CHECK(child >= 0);
	if (child == 0) {
		alarm(10);
		close(ready[0]);
		close(release[1]);
		if (separate)
			adopt("gulag/restrict!v=1!net=deny");
		CHECK(write(ready[1], "x", 1) == 1);
		CHECK(read(release[0], &byte, 1) == 1 && byte == 'x');
		_exit(0);
	}
	close(ready[1]);
	close(release[0]);
	CHECK(read(ready[0], &byte, 1) == 1 && byte == 'x');
	if (separate)
		adopt("gulag/restrict!v=1!net=deny");
	errno = 0;
	priority = getpriority(PRIO_PROCESS, child);
	CHECK(priority != -1 || errno == 0);
	if (separate) {
		/* Same text is not authority over an independently adopted label. */
		CHECK(kill(child, 0) == -1 && errno == EPERM);
		CHECK(setpriority(PRIO_PROCESS, child, priority + 1) == -1 &&
		    errno == EPERM);
	} else {
		CHECK(kill(child, 0) == 0);
		CHECK(setpriority(PRIO_PROCESS, child, priority + 1) == 0);
	}
	CHECK(ptrace(PT_ATTACH, child, NULL, 0) == -1 && errno == EPERM);
	CHECK(write(release[1], "x", 1) == 1);
	CHECK(waitpid(child, &status, 0) == child);
	CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
	close(ready[0]);
	close(release[1]);
}

int
main(void)
{
	run_child(immutable_label, 0, 0);
	run_child(process_family, 0, 0);
	run_child(process_family, 1, 0);
	return (0);
}
