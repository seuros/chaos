/* Exercise the production decisions without loading a kernel module. */
#include <sys/types.h>
#include <sys/socket.h>
#include <assert.h>
#include <stdbool.h>
#include "socket_policy.h"

int
main(void)
{
	static const int domains[] = {AF_LOCAL, AF_INET, AF_INET6, AF_ROUTE};
	static const int types[] = {
		SOCK_STREAM, SOCK_DGRAM, SOCK_RAW, SOCK_SEQPACKET
	};
	unsigned int d, t;
	bool local_ipc;

	for (d = 0; d < sizeof(domains) / sizeof(domains[0]); d++) {
		assert(gulag_socket_create_allowed(false, domains[d]));
		assert(gulag_socket_create_allowed(true, domains[d]) ==
		    (domains[d] == AF_LOCAL));
		for (t = 0; t < sizeof(types) / sizeof(types[0]); t++) {
			local_ipc = domains[d] == AF_LOCAL &&
			    (types[t] == SOCK_STREAM || types[t] == SOCK_SEQPACKET);
			for (int rx = 0; rx <= 1; rx++) {
				assert(gulag_socket_io_allowed(false, domains[d],
				    types[t], false, false, rx));
				assert(!gulag_socket_io_allowed(true, domains[d],
				    types[t], false, false, rx));
				assert(gulag_socket_io_allowed(true, domains[d],
				    types[t], true, false, rx) == local_ipc);
				assert(gulag_socket_io_allowed(true, domains[d],
				    types[t], false, true, rx) == (local_ipc && rx));
			}
		}
	}
	/* Unknown address families/types must not gain restricted access. */
	assert(!gulag_socket_create_allowed(true, -1));
	assert(!gulag_socket_io_allowed(true, AF_LOCAL, -1, true, false, true));
	return (0);
}
