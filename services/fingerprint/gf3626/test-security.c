/* SPDX-License-Identifier: LGPL-2.1-or-later */
/* Security boundary unit tests for gf3626-qtee-worker defensive hardening.
 *
 * Tests genuine production helpers directly (zero stubs/bypass):
 *  1. Fail-closed Gatekeeper HAT authorization without enroll.sock (-ENOKEY, zeroed HAT).
 *  2. Trusted file boundary checks (O_NOFOLLOW symlink rejection, O_NONBLOCK FIFO
 *     non-hanging rejection, group/world-writable rejection, non-root owner rejection,
 *     and valid root-owned read-only acceptance).
 *  3. Resident serve-mode suppression of GF3626_TA_DIR / GF3626_HAL_SO / GF3626_PROFILE
 *     and profile-2 fallback preservation under serve mode.
 *  4. Peer executable whitelist validation + real cross-process fork()/AF_UNIX/SO_PEERCRED
 *     handshakes matching gf3626-qtee-resident.service (minimal CAP_SYS_PTRACE-only capset)
 *     and zero-capability (CapEff=0/CapPrm=0) boundary verification.
 *  5. Storage backup O_TRUNC truncation (no trailing stale ciphertext), double-.bak
 *     rejection (foo.bak -> EINVAL), and root-only dir check.
 */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>

#define GOODIX_NATIVE_GROUP 941003u
#define CAP_SYS_PTRACE_BIT 19u
static volatile sig_atomic_t worker_stopping;

#include "../goodix/goodix-authorization.h"
#include "gf3626-packets.h"
#include "gf3626-security.h"
#include "gf3626-ta.h"

#ifdef TEST_WITH_STORAGE
#include "qcomtee_object.h"
#include "qcomtee_object_types.h"
#include "gf3626-storage.h"
#endif

static void write_exact(const char *path, const void *buf, size_t len, mode_t mode)
{
	int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, mode);
	assert(fd >= 0);
	size_t off = 0;
	while (off < len) {
		ssize_t n = write(fd, (const uint8_t *)buf + off, len - off);
		assert(n > 0);
		off += (size_t)n;
	}
	assert(fchmod(fd, mode) == 0);
	assert(close(fd) == 0);
}

static void test_hat_fail_closed(void)
{
	/* Ensure enroll.sock is absent in the test environment. */
	assert(!authorization_available());

	uint8_t hat[GF_HAT_SIZE];
	memset(hat, 0xa5, sizeof(hat));
	const char *stage = NULL;
	int rc = gf_authorize_qtee_token(0x1122334455667788ULL, hat, &stage);
	assert(rc == -ENOKEY);
	assert(stage != NULL && strcmp(stage, "authorization_unavailable") == 0);
	for (size_t i = 0; i < sizeof(hat); i++)
		assert(hat[i] == 0);

	/* Zero challenge must also be rejected and keep HAT zeroed. */
	memset(hat, 0x5a, sizeof(hat));
	stage = NULL;
	rc = gf_authorize_qtee_token(0, hat, &stage);
	assert(rc == -EPROTO);
	assert(stage != NULL && strcmp(stage, "challenge_missing") == 0);
	for (size_t i = 0; i < sizeof(hat); i++)
		assert(hat[i] == 0);

	printf("PASS [hat_fail_closed] rc=-ENOKEY (%d), hat=69x0x00\n", -ENOKEY);
}

static void test_trusted_file_boundaries(void)
{
	char dir[] = "/tmp/gf3626-sec-file-XXXXXX";
	assert(mkdtemp(dir) != NULL);

	char reg_path[PATH_MAX];
	char sym_path[PATH_MAX];
	char gw_path[PATH_MAX];
	char ww_path[PATH_MAX];
	char nonroot_path[PATH_MAX];
	char fifo_path[PATH_MAX];

	snprintf(reg_path, sizeof(reg_path), "%s/trusted.bin", dir);
	snprintf(sym_path, sizeof(sym_path), "%s/symlink.bin", dir);
	snprintf(gw_path, sizeof(gw_path), "%s/group-writable.bin", dir);
	snprintf(ww_path, sizeof(ww_path), "%s/world-writable.bin", dir);
	snprintf(nonroot_path, sizeof(nonroot_path), "%s/nonroot.bin", dir);
	snprintf(fifo_path, sizeof(fifo_path), "%s/trap.fifo", dir);

	const char payload[] = "TRUSTED-PAYLOAD";
	write_exact(reg_path, payload, sizeof(payload) - 1, 0644);
	assert(symlink(reg_path, sym_path) == 0);
	write_exact(gw_path, payload, sizeof(payload) - 1, 0664);
	write_exact(ww_path, payload, sizeof(payload) - 1, 0646);
	write_exact(nonroot_path, payload, sizeof(payload) - 1, 0600);
	assert(mkfifo(fifo_path, 0600) == 0);

	/* 1. Symlink must be rejected with -ELOOP (O_NOFOLLOW). */
	uint8_t *buf = NULL;
	size_t len = 0;
	assert(gf_open_trusted_ro_file(sym_path, 4096, NULL) == -ELOOP);
	assert(gf3626_read_file(sym_path, &buf, &len, 4096) == -ELOOP);
	assert(buf == NULL);

	/* 2. FIFO must be rejected immediately with -EINVAL (O_NONBLOCK, zero hang). */
	pid_t fpid = fork();
	assert(fpid >= 0);
	if (fpid == 0) {
		alarm(2);
		uint8_t *fbuf = NULL;
		size_t flen = 0;
		if (gf_open_trusted_ro_file(fifo_path, 4096, NULL) != -EINVAL)
			_exit(11);
		if (gf3626_read_file(fifo_path, &fbuf, &flen, 4096) != -EINVAL)
			_exit(12);
		if (fbuf != NULL)
			_exit(13);
		_exit(0);
	}
	int fstatus = 0;
	assert(waitpid(fpid, &fstatus, 0) == fpid);
	assert(WIFEXITED(fstatus) && WEXITSTATUS(fstatus) == 0);

	/* 3. Group/world writable files must be rejected with -EPERM. */
	assert(gf_open_trusted_ro_file(gw_path, 4096, NULL) == -EPERM);
	assert(gf3626_read_file(gw_path, &buf, &len, 4096) == -EPERM);
	assert(gf_open_trusted_ro_file(ww_path, 4096, NULL) == -EPERM);
	assert(gf3626_read_file(ww_path, &buf, &len, 4096) == -EPERM);

	/* 4. Non-root owner must be rejected with -EPERM; root-owned 0644 accepted. */
	if (geteuid() == 0) {
		assert(chown(nonroot_path, 65534, 65534) == 0);
		assert(gf_open_trusted_ro_file(nonroot_path, 4096, NULL) == -EPERM);
		assert(gf3626_read_file(nonroot_path, &buf, &len, 4096) == -EPERM);

		struct stat st = { 0 };
		int fd = gf_open_trusted_ro_file(reg_path, 4096, &st);
		assert(fd >= 0);
		assert(st.st_uid == 0 && (size_t)st.st_size == sizeof(payload) - 1);
		close(fd);

		assert(gf3626_read_file(reg_path, &buf, &len, 4096) == 0);
		assert(len == sizeof(payload) - 1);
		assert(memcmp(buf, payload, len) == 0);
		free(buf);
	} else {
		/* Running unprivileged: our newly created file is non-root, must be rejected. */
		assert(gf_open_trusted_ro_file(nonroot_path, 4096, NULL) == -EPERM);
		assert(gf3626_read_file(nonroot_path, &buf, &len, 4096) == -EPERM);
	}

	unlink(fifo_path);
	unlink(sym_path);
	unlink(gw_path);
	unlink(ww_path);
	unlink(nonroot_path);
	unlink(reg_path);
	rmdir(dir);

	printf("PASS [trusted_file_boundaries] (including non-blocking FIFO reject)\n");
}

static void test_serve_mode_env_lockdown(void)
{
	assert(setenv("GF3626_TA_DIR", "/tmp/attacker-ta", 1) == 0);
	assert(setenv("GF3626_HAL_SO", "/tmp/attacker-hal.so", 1) == 0);
	assert(setenv("GF3626_PROFILE", "7", 1) == 0);

	/* Resident serve mode must ignore all environment overrides. */
	const char *ta = gf_resolve_env_path(true, "GF3626_TA_DIR", "/run/stock-firmware/modem/image");
	assert(strcmp(ta, "/run/stock-firmware/modem/image") == 0);
	const char *hal = gf_resolve_env_path(true, "GF3626_HAL_SO", "/run/stock-firmware/odm/lib64/libgf_hal.so");
	assert(strcmp(hal, "/run/stock-firmware/odm/lib64/libgf_hal.so") == 0);
	assert(gf_resolve_env_profile(true, "GF3626_PROFILE") == 0);

	/* Serve mode must still allow profile-2 fallback even if GF3626_PROFILE=evil is injected. */
	assert(setenv("GF3626_PROFILE", "evil", 1) == 0);
	assert(gf_resolve_env_profile(true, "GF3626_PROFILE") == 0);
	assert(gf_allow_profile_fallback(true, 0, "GF3626_PROFILE"));
	assert(!gf_allow_profile_fallback(true, 2, "GF3626_PROFILE"));
	/* Non-serve mode respects explicit GF3626_PROFILE override by suppressing fallback. */
	assert(!gf_allow_profile_fallback(false, 0, "GF3626_PROFILE"));

	assert(setenv("GF3626_PROFILE", "7", 1) == 0);
	/* Non-serve diagnostic mode still receives env (and relies on O_NOFOLLOW+root checks). */
	assert(strcmp(gf_resolve_env_path(false, "GF3626_TA_DIR", "/default"), "/tmp/attacker-ta") == 0);
	assert(strcmp(gf_resolve_env_path(false, "GF3626_HAL_SO", "/default"), "/tmp/attacker-hal.so") == 0);
	assert(gf_resolve_env_profile(false, "GF3626_PROFILE") == 7);

	unsetenv("GF3626_TA_DIR");
	unsetenv("GF3626_HAL_SO");
	unsetenv("GF3626_PROFILE");
	assert(gf_allow_profile_fallback(false, 0, "GF3626_PROFILE"));

	printf("PASS [serve_mode_env_lockdown] (including profile-2 fallback under GF3626_PROFILE=evil)\n");
}

static void set_exact_caps_low_mask(uint32_t low_mask)
{
	struct {
		uint32_t version;
		int pid;
	} hdr = { 0x20080522u /* _LINUX_CAPABILITY_VERSION_3 */, 0 };
	struct {
		uint32_t effective;
		uint32_t permitted;
		uint32_t inheritable;
	} data[2];
	memset(data, 0, sizeof(data));
	data[0].effective = low_mask;
	data[0].permitted = low_mask;
	if (syscall(SYS_capset, &hdr, data) != 0)
		_exit(21);
	struct {
		uint32_t effective;
		uint32_t permitted;
		uint32_t inheritable;
	} verify[2];
	memset(verify, 0xff, sizeof(verify));
	if (syscall(SYS_capget, &hdr, verify) != 0)
		_exit(22);
	if (verify[0].effective != low_mask || verify[1].effective != 0 ||
	    verify[0].permitted != low_mask || verify[1].permitted != 0 ||
	    verify[0].inheritable != 0 || verify[1].inheritable != 0)
		_exit(23);
}

static char connect_and_read_verdict(const char *sock_path)
{
	int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
	if (fd < 0)
		return '?';
	struct sockaddr_un addr = { .sun_family = AF_UNIX };
	snprintf(addr.sun_path, sizeof(addr.sun_path), "%s", sock_path);
	if (connect(fd, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
		close(fd);
		return '?';
	}
	char ch = '?';
	ssize_t n = read(fd, &ch, 1);
	close(fd);
	return n == 1 ? ch : '?';
}

static pid_t spawn_peer_check_server(const char *sock_path, uint32_t cap_mask,
				     int num_clients, int ready_pipe[2])
{
	pid_t srv = fork();
	assert(srv >= 0);
	if (srv == 0) {
		alarm(10);
		close(ready_pipe[0]);
		set_exact_caps_low_mask(cap_mask);
		if (prctl(PR_SET_DUMPABLE, 0) != 0)
			_exit(24);

		int lfd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
		if (lfd < 0)
			_exit(25);
		struct sockaddr_un addr = { .sun_family = AF_UNIX };
		snprintf(addr.sun_path, sizeof(addr.sun_path), "%s", sock_path);
		if (bind(lfd, (struct sockaddr *)&addr, sizeof(addr)) != 0 ||
		    listen(lfd, 4) != 0)
			_exit(26);

		char rdy = 'R';
		if (write(ready_pipe[1], &rdy, 1) != 1)
			_exit(27);
		close(ready_pipe[1]);

		for (int i = 0; i < num_clients; i++) {
			int cfd = accept4(lfd, NULL, NULL, SOCK_CLOEXEC);
			if (cfd < 0)
				_exit(28);
			struct ucred peer = {
				.pid = -1,
				.uid = (uid_t)-1,
				.gid = (gid_t)-1,
			};
			socklen_t psz = sizeof(peer);
			bool ok = getsockopt(cfd, SOL_SOCKET, SO_PEERCRED, &peer, &psz) == 0 &&
				  psz == sizeof(peer) &&
				  peer.uid == geteuid() &&
				  peer.pid > 1 &&
				  gf_peer_exe_allowed(peer.pid);
			char verdict = ok ? 'Y' : 'N';
			if (write(cfd, &verdict, 1) != 1)
				_exit(29);
			close(cfd);
		}
		close(lfd);
		_exit(0);
	}
	close(ready_pipe[1]);
	char rdy = 0;
	assert(read(ready_pipe[0], &rdy, 1) == 1 && rdy == 'R');
	close(ready_pipe[0]);
	return srv;
}

static void test_cross_process_peer_exe_caps(void)
{
	char dir[] = "/tmp/gf3626-sec-ipc-XXXXXX";
	assert(mkdtemp(dir) != NULL);
	assert(chmod(dir, 0700) == 0);

	char sock_path[100];
	int sn = snprintf(sock_path, sizeof(sock_path), "%s/worker.sock", dir);
	assert(sn > 0 && (size_t)sn < sizeof(sock_path));

	/* Part A: Exact match for gf3626-qtee-resident.service (CAP_SYS_PTRACE only,
	 * no CAP_SYS_ADMIN, server PR_SET_DUMPABLE=0). Runs when euid==0. */
	if (geteuid() == 0) {
		int ready_pipe[2];
		assert(pipe(ready_pipe) == 0);
		pid_t srv = spawn_peer_check_server(sock_path, 1u << CAP_SYS_PTRACE_BIT, 3, ready_pipe);

		/* A1: Privileged root client (full CapPrm, dumpable=1, matching resident_client). */
		pid_t c1 = fork();
		assert(c1 >= 0);
		if (c1 == 0) {
			alarm(5);
			char v = connect_and_read_verdict(sock_path);
			_exit(v == 'Y' ? 0 : 31);
		}
		int st1 = 0;
		assert(waitpid(c1, &st1, 0) == c1);
		assert(WIFEXITED(st1) && WEXITSTATUS(st1) == 0);

		/* A2: Privileged root client even with PR_SET_DUMPABLE=0 succeeds under CAP_SYS_PTRACE. */
		pid_t c2 = fork();
		assert(c2 >= 0);
		if (c2 == 0) {
			alarm(5);
			if (prctl(PR_SET_DUMPABLE, 0) != 0)
				_exit(32);
			char v = connect_and_read_verdict(sock_path);
			_exit(v == 'Y' ? 0 : 33);
		}
		int st2 = 0;
		assert(waitpid(c2, &st2, 0) == c2);
		assert(WIFEXITED(st2) && WEXITSTATUS(st2) == 0);

		/* A3: Unauthorized foreign root executable (/usr/bin/python3) must be rejected. */
		pid_t c3 = fork();
		assert(c3 >= 0);
		if (c3 == 0) {
			alarm(5);
			execl("/usr/bin/python3", "python3", "-c",
			      "import socket, sys; "
			      "s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); "
			      "s.connect(sys.argv[1]); "
			      "d = s.recv(1); s.close(); "
			      "sys.exit(0 if d == b'N' else 41)",
			      sock_path, (char *)NULL);
			_exit(42);
		}
		int st3 = 0;
		assert(waitpid(c3, &st3, 0) == c3);
		assert(WIFEXITED(st3) && WEXITSTATUS(st3) == 0);

		int srv_st = 0;
		assert(waitpid(srv, &srv_st, 0) == srv);
		assert(WIFEXITED(srv_st) && WEXITSTATUS(srv_st) == 0);
		unlink(sock_path);
	}

	/* Part B: Zero-capability server (CapEff=0/CapPrm=0) boundary proof:
	 * - accepts CapPrm=0 + dumpable=1 authorized client
	 * - rejects unauthorized python3 client
	 * - rejects CapPrm=0 + PR_SET_DUMPABLE=0 client (proving kernel ptrace_may_access)
	 * - when euid==0, rejects full-CapPrm root client (proving security/commoncap.c cap_issubset) */
	int n_zero_clients = (geteuid() == 0) ? 4 : 3;
	int ready_pipe2[2];
	assert(pipe(ready_pipe2) == 0);
	pid_t srv2 = spawn_peer_check_server(sock_path, 0u, n_zero_clients, ready_pipe2);

	/* B1: CapPrm=0 + dumpable=1 authorized client -> accepted */
	pid_t z1 = fork();
	assert(z1 >= 0);
	if (z1 == 0) {
		alarm(5);
		set_exact_caps_low_mask(0u);
		char v = connect_and_read_verdict(sock_path);
		_exit(v == 'Y' ? 0 : 61);
	}
	int zst1 = 0;
	assert(waitpid(z1, &zst1, 0) == z1);
	assert(WIFEXITED(zst1) && WEXITSTATUS(zst1) == 0);

	/* B2: Unauthorized python3 client -> rejected */
	pid_t z2 = fork();
	assert(z2 >= 0);
	if (z2 == 0) {
		alarm(5);
		set_exact_caps_low_mask(0u);
		execl("/usr/bin/python3", "python3", "-c",
		      "import socket, sys; "
		      "s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); "
		      "s.connect(sys.argv[1]); "
		      "d = s.recv(1); s.close(); "
		      "sys.exit(0 if d == b'N' else 62)",
		      sock_path, (char *)NULL);
		_exit(63);
	}
	int zst2 = 0;
	assert(waitpid(z2, &zst2, 0) == z2);
	assert(WIFEXITED(zst2) && WEXITSTATUS(zst2) == 0);

	/* B3: CapPrm=0 + PR_SET_DUMPABLE=0 client -> rejected under CapEff=0 */
	pid_t z3 = fork();
	assert(z3 >= 0);
	if (z3 == 0) {
		alarm(5);
		set_exact_caps_low_mask(0u);
		if (prctl(PR_SET_DUMPABLE, 0) != 0)
			_exit(64);
		char v = connect_and_read_verdict(sock_path);
		_exit(v == 'N' ? 0 : 65);
	}
	int zst3 = 0;
	assert(waitpid(z3, &zst3, 0) == z3);
	assert(WIFEXITED(zst3) && WEXITSTATUS(zst3) == 0);

	/* B4 (root): Full-CapPrm client fails cap_issubset under CapEff=0 server */
	if (geteuid() == 0) {
		pid_t z4 = fork();
		assert(z4 >= 0);
		if (z4 == 0) {
			alarm(5);
			char v = connect_and_read_verdict(sock_path);
			_exit(v == 'N' ? 0 : 66);
		}
		int zst4 = 0;
		assert(waitpid(z4, &zst4, 0) == z4);
		assert(WIFEXITED(zst4) && WEXITSTATUS(zst4) == 0);
	}

	int srv2_st = 0;
	assert(waitpid(srv2, &srv2_st, 0) == srv2);
	assert(WIFEXITED(srv2_st) && WEXITSTATUS(srv2_st) == 0);

	unlink(sock_path);
	rmdir(dir);

	printf("PASS [cross_process_peer_exe_caps] (CAP_SYS_PTRACE-only service handshake + CapEff=0 boundary verified)\n");
}

static void test_peer_exe_whitelist(void)
{
	const char *self = "/usr/lib/phonewave-fingerprint/gf3626-qtee-worker";

	/* Allowed exact executable paths. */
	assert(gf_exe_path_is_allowed(self, self));
	assert(gf_exe_path_is_allowed("/usr/lib/phonewave-fingerprint/helper", self));
	assert(gf_exe_path_is_allowed("/usr/lib/phonewave-fingerprint/gf3626-qtee-worker", self));
	assert(gf_exe_path_is_allowed("/usr/lib/phonewave-fingerprint/gf3626-worker", self));

	/* Disallowed paths: deleted suffix, prefix spoofing, traversal, arbitrary binaries. */
	assert(!gf_exe_path_is_allowed(NULL, self));
	assert(!gf_exe_path_is_allowed("", self));
	assert(!gf_exe_path_is_allowed("relative/helper", self));
	assert(!gf_exe_path_is_allowed("/usr/lib/phonewave-fingerprint/helper (deleted)", self));
	assert(!gf_exe_path_is_allowed("/usr/lib/phonewave-fingerprint/gf3626-qtee-worker (deleted)", self));
	assert(!gf_exe_path_is_allowed("/usr/lib/phonewave-fingerprint/helper-evil", self));
	assert(!gf_exe_path_is_allowed("/usr/lib/phonewave-fingerprint/helper/evil", self));
	assert(!gf_exe_path_is_allowed("/usr/lib/phonewave-fingerprint/../bin/sh", self));
	assert(!gf_exe_path_is_allowed("/tmp/attacker", self));
	assert(!gf_exe_path_is_allowed("/usr/bin/python3", self));

	/* Self pid should match self_exe when pid > 1. */
	if (getpid() > 1)
		assert(gf_peer_exe_allowed(getpid()));
	assert(!gf_peer_exe_allowed(0));
	assert(!gf_peer_exe_allowed(1));

	printf("PASS [peer_exe_whitelist]\n");
}

#ifdef TEST_WITH_STORAGE
static void test_storage_backup_trunc_and_dir_owner(void)
{
	char dir[] = "/tmp/gf3626-sec-store-XXXXXX";
	assert(mkdtemp(dir) != NULL);
	assert(chmod(dir, 0700) == 0);

	/* 1. Reject overly permissive directory mode (0755). */
	char bad_mode_dir[PATH_MAX];
	snprintf(bad_mode_dir, sizeof(bad_mode_dir), "%s/badmode", dir);
	assert(mkdir(bad_mode_dir, 0755) == 0);
	assert(chmod(bad_mode_dir, 0755) == 0);
	assert(gf_storage_open_dir(bad_mode_dir, 0) < 0);
	assert(errno == EACCES);

	/* 2. Reject non-root directory owner. */
	char nonroot_dir[PATH_MAX];
	snprintf(nonroot_dir, sizeof(nonroot_dir), "%s/nonroot", dir);
	assert(mkdir(nonroot_dir, 0700) == 0);
	assert(chmod(nonroot_dir, 0700) == 0);
	if (geteuid() == 0) {
		assert(chown(nonroot_dir, 65534, 65534) == 0);
		assert(gf_storage_open_dir(nonroot_dir, 0) < 0);
		assert(errno == EACCES);
	} else {
		assert(gf_storage_open_dir(nonroot_dir, 0) < 0);
		assert(errno == EACCES);
	}

	/* 3. Verify gf_storage_backup truncates stale .bak tail completely (O_TRUNC). */
	char tpl_dir[256];
	snprintf(tpl_dir, sizeof(tpl_dir), "%s/templates", dir);
	assert(mkdir(tpl_dir, 0700) == 0);
	assert(chmod(tpl_dir, 0700) == 0);

	int dir_fd;
	if (geteuid() == 0) {
		dir_fd = gf_storage_open_dir(tpl_dir, 0);
		assert(dir_fd >= 0);
	} else {
		dir_fd = open(tpl_dir, O_RDONLY | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW);
		assert(dir_fd >= 0);
	}

	struct gf_storage s;
	memset(&s, 0, sizeof(s));
	s.dir_fd = dir_fd;
	for (int i = 0; i < GF_STORAGE_HANDLES; i++)
		s.files[i] = -1;

	/* Seed an old 4096-byte backup filled with 0xDE (stale ciphertext). */
	char bak_path[PATH_MAX];
	char src_path[PATH_MAX];
	char dbl_bak_path[PATH_MAX];
	snprintf(bak_path, sizeof(bak_path), "%s/tpl_0.bin.bak", tpl_dir);
	snprintf(src_path, sizeof(src_path), "%s/tpl_0.bin", tpl_dir);
	snprintf(dbl_bak_path, sizeof(dbl_bak_path), "%s/foo.bak.bak", tpl_dir);

	uint8_t old_bak[4096];
	memset(old_bak, 0xde, sizeof(old_bak));
	write_exact(bak_path, old_bak, sizeof(old_bak), 0600);

	uint8_t new_src[128];
	memset(new_src, 0x42, sizeof(new_src));
	write_exact(src_path, new_src, sizeof(new_src), 0600);

	int src_fd = open(src_path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW);
	assert(src_fd >= 0);
	assert(gf_storage_backup(&s, src_fd, "tpl_0.bin") == 0);
	close(src_fd);

	/* Verify backup file is strictly truncated to 128 bytes with zero stale tail. */
	struct stat bst;
	assert(lstat(bak_path, &bst) == 0);
	assert(bst.st_size == (off_t)sizeof(new_src));

	uint8_t readback[256];
	int bfd = open(bak_path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW);
	assert(bfd >= 0);
	ssize_t got = read(bfd, readback, sizeof(readback));
	close(bfd);
	assert(got == (ssize_t)sizeof(new_src));
	assert(memcmp(readback, new_src, sizeof(new_src)) == 0);

	/* Confirm .bak suffix rejection (prevents foo.bak -> foo.bak.bak) and double-.bak rejection. */
	src_fd = open(src_path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW);
	assert(src_fd >= 0);
	assert(gf_storage_backup(&s, src_fd, "foo.bak") < 0 && errno == EINVAL);
	assert(lstat(dbl_bak_path, &bst) < 0 && errno == ENOENT);
	assert(gf_storage_backup(&s, src_fd, "x.bak.bak") < 0 && errno == EINVAL);
	close(src_fd);
	gf_storage_stop(&s);
	(void)gf_storage_start;

	close(dir_fd);
	unlink(bak_path);
	unlink(src_path);
	rmdir(tpl_dir);
	rmdir(bad_mode_dir);
	rmdir(nonroot_dir);
	rmdir(dir);

	printf("PASS [storage_backup_trunc_and_dir_owner] (including foo.bak -> EINVAL)\n");
}
#endif

int main(void)
{
	test_hat_fail_closed();
	test_trusted_file_boundaries();
	test_serve_mode_env_lockdown();
	test_peer_exe_whitelist();
	test_cross_process_peer_exe_caps();
#ifdef TEST_WITH_STORAGE
	test_storage_backup_trunc_and_dir_owner();
#endif
	printf("ALL gf3626 security tests passed\n");
	return 0;
}
