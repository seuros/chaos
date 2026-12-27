/* SPDX-License-Identifier: BSD-2-Clause */
#ifndef GULAG_DRIVER_TEST_H
#define GULAG_DRIVER_TEST_H

#include <sys/types.h>
#include <sys/mac.h>
#include <sys/wait.h>
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>

#define CHECK(expr) do {							\
	if (!(expr)) {							\
		fprintf(stderr, "%s:%d: %s (errno=%d)\n",			\
		    __FILE__, __LINE__, #expr, errno);			\
		exit(1);						\
	}								\
} while (0)

static void
adopt(const char *text)
{
	mac_t label;

	CHECK(mac_from_text(&label, text) == 0);
	CHECK(mac_set_proc(label) == 0);
	mac_free(label);
}

/* A fresh child per adoption keeps the test runner itself unconfined. */
static void
run_child(void (*probe)(int, int), int first, int second)
{
	pid_t child;
	int status;

	child = fork();
	CHECK(child >= 0);
	if (child == 0) {
		alarm(10);
		probe(first, second);
		_exit(0);
	}
	CHECK(waitpid(child, &status, 0) == child);
	CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

#endif
