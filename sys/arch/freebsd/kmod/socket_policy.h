/* SPDX-License-Identifier: BSD-2-Clause */
#ifndef GULAG_SOCKET_POLICY_H
#define GULAG_SOCKET_POLICY_H

/*
 * Shared by the real hooks and the offline decision-matrix test.
 * Local stream/seqpacket pairs are deliberate IPC capabilities, not proof
 * that a peer is confined. The launcher must not pass ambient broker sockets.
 * Datagram sendto() must never bypass the connect/bind checks.
 */
static bool
gulag_socket_create_allowed(bool net_deny, int domain)
{
	return (!net_deny || domain == AF_LOCAL);
}

static bool
gulag_socket_io_allowed(bool net_deny, int domain, int type, bool connected,
    bool disconnected, bool receiving)
{
	/* A closed peer can leave queued data followed by EOF, not a send right. */
	return (!net_deny || (domain == AF_LOCAL &&
	    (type == SOCK_STREAM || type == SOCK_SEQPACKET) &&
	    (connected || (receiving && disconnected))));
}

#endif
