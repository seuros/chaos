/* Opt-in syscall tests: opens sockets BEFORE immutable policy adoption. */
#include <sys/socket.h>
#include <sys/uio.h>
#include <netinet/in.h>
#include <aio.h>
#include <stdbool.h>
#include <string.h>
#include "driver_test.h"

static void
inet_pair(int domain, int type, int pair[2])
{
	struct sockaddr_storage address;
	struct sockaddr_in *v4 = (struct sockaddr_in *)&address;
	struct sockaddr_in6 *v6 = (struct sockaddr_in6 *)&address;
	socklen_t size;
	int server;

	memset(&address, 0, sizeof(address));
	if (domain == AF_INET) {
		size = sizeof(*v4);
		v4->sin_len = size;
		v4->sin_family = AF_INET;
		v4->sin_addr.s_addr = htonl(INADDR_LOOPBACK);
	} else {
		size = sizeof(*v6);
		v6->sin6_len = size;
		v6->sin6_family = AF_INET6;
		v6->sin6_addr = in6addr_loopback;
	}
	server = socket(domain, type, 0);
	CHECK(server >= 0);
	CHECK(bind(server, (struct sockaddr *)&address, size) == 0);
	CHECK(getsockname(server, (struct sockaddr *)&address, &size) == 0);
	if (type == SOCK_STREAM)
		CHECK(listen(server, 1) == 0);
	pair[0] = socket(domain, type, 0);
	CHECK(pair[0] >= 0);
	CHECK(connect(pair[0], (struct sockaddr *)&address, size) == 0);
	if (type == SOCK_STREAM) {
		pair[1] = accept(server, NULL, NULL);
		CHECK(pair[1] >= 0);
		close(server);
	} else {
		CHECK(getsockname(pair[0], (struct sockaddr *)&address, &size) == 0);
		CHECK(connect(server, (struct sockaddr *)&address, size) == 0);
		pair[1] = server;
	}
}

/*
 * Not an ABI 1 gate. Stock FreeBSD checks socket AIO against the opener
 * credential, so a socket opened before adoption can still complete. EPERM
 * means a newer kernel checked the submitter too. Any other error is a
 * broken AIO setup, not a policy result.
 */
static void
aio_stock_kernel(int fd, bool writing)
{
	struct aiocb job;
	char byte = 'x';
	int result;

	memset(&job, 0, sizeof(job));
	job.aio_fildes = fd;
	job.aio_buf = &byte;
	job.aio_nbytes = 1;
	errno = 0;
	result = writing ? aio_write(&job) : aio_read(&job);
	if (result == -1) {
		CHECK(errno == EPERM);
		return;
	}
	CHECK(result == 0);
	while ((result = aio_error(&job)) == EINPROGRESS)
		usleep(1000);
	if (result == EPERM) {
		CHECK(aio_return(&job) == -1);
		return;
	}
	CHECK(result == 0);
	CHECK(aio_return(&job) == 1);
}

static void
socket_io(int domain, int type)
{
	struct msghdr message;
	struct iovec iov;
	char byte;
	int pair[2];
	bool denied;

	if (domain == AF_LOCAL)
		CHECK(socketpair(domain, type, 0, pair) == 0);
	else
		inet_pair(domain, type, pair);
	/* Ensure receive would succeed, not EAGAIN/ENOTCONN, without the MAC. */
	CHECK(write(pair[1], "x", 1) == 1);
	adopt("gulag/restrict!v=1!net=deny");
	denied = domain != AF_LOCAL || type == SOCK_DGRAM;
	if (!denied) {
		CHECK(read(pair[0], &byte, 1) == 1 && byte == 'x');
		CHECK(write(pair[0], "y", 1) == 1);
		CHECK(read(pair[1], &byte, 1) == 1 && byte == 'y');
		CHECK(write(pair[1], "z", 1) == 1);
		CHECK(close(pair[1]) == 0);
		CHECK(read(pair[0], &byte, 1) == 1 && byte == 'z');
		CHECK(recv(pair[0], &byte, 1, MSG_DONTWAIT) == 0);
		CHECK(send(pair[0], "x", 1, MSG_NOSIGNAL) == -1 && errno == EPERM);
		return;
	}
	CHECK(recv(pair[0], &byte, 1, MSG_DONTWAIT) == -1 && errno == EPERM);
	CHECK(read(pair[0], &byte, 1) == -1 && errno == EPERM);
	memset(&message, 0, sizeof(message));
	iov.iov_base = &byte;
	iov.iov_len = 1;
	message.msg_iov = &iov;
	message.msg_iovlen = 1;
	CHECK(recvmsg(pair[0], &message, MSG_DONTWAIT) == -1 && errno == EPERM);
	CHECK(send(pair[0], "y", 1, 0) == -1 && errno == EPERM);
	CHECK(write(pair[0], "y", 1) == -1 && errno == EPERM);
	CHECK(sendmsg(pair[0], &message, 0) == -1 && errno == EPERM);
	aio_stock_kernel(pair[0], false);
	aio_stock_kernel(pair[0], true);
}

static void
socket_listen(int domain, int unused)
{
	int fd;

	(void)unused;
	fd = socket(domain, SOCK_STREAM, 0);
	CHECK(fd >= 0);
	adopt("gulag/restrict!v=1!net=deny");
	CHECK(listen(fd, 1) == -1 && errno == EPERM);
}

static void
network_enabled(int domain, int type)
{
	int pair[2];
	char byte;

	adopt("gulag/restrict!v=1");
	inet_pair(domain, type, pair);
	CHECK(write(pair[0], "x", 1) == 1);
	CHECK(read(pair[1], &byte, 1) == 1 && byte == 'x');
}

int
main(void)
{
	const int domains[] = {AF_INET, AF_INET6};
	const int types[] = {SOCK_STREAM, SOCK_DGRAM};
	unsigned int d, t;

	for (d = 0; d < sizeof(domains) / sizeof(domains[0]); d++) {
		for (t = 0; t < sizeof(types) / sizeof(types[0]); t++) {
			run_child(socket_io, domains[d], types[t]);
			run_child(network_enabled, domains[d], types[t]);
		}
		run_child(socket_listen, domains[d], 0);
	}
	run_child(socket_io, AF_LOCAL, SOCK_STREAM);
	run_child(socket_io, AF_LOCAL, SOCK_SEQPACKET);
	run_child(socket_io, AF_LOCAL, SOCK_DGRAM);
	run_child(socket_listen, AF_LOCAL, 0);
	return (0);
}
