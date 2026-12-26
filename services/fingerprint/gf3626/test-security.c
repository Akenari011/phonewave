/* SPDX-License-Identifier: LGPL-2.1-or-later */
/* Security boundary unit tests for gf3626-qtee-worker defensive hardening.
 *
 * Tests genuine production helpers directly (zero stubs/bypass):
 *  1. Fail-closed Gatekeeper HAT authorization without enroll.sock (-ENOKEY, zeroed HAT).
 *  2. Trusted file boundary checks (O_NOFOLLOW symlink rejection, group/world-writable
 *     rejection, non-root owner rejection, and valid root-owned read-only acceptance).
 *  3. Resident serve-mode suppression of GF3626_TA_DIR / GF3626_HAL_SO / GF3626_PROFILE.
 *  4. Peer executable whitelist validation (rejects (deleted), prefix spoofing, traversal).
 *  5. Storage backup O_TRUNC truncation (no trailing stale ciphertext) and root-only dir check.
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
#include <sys/stat.h>
#include <unistd.h>

#define GOODIX_NATIVE_GROUP 941003u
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

	snprintf(reg_path, sizeof(reg_path), "%s/trusted.bin", dir);
	snprintf(sym_path, sizeof(sym_path), "%s/symlink.bin", dir);
	snprintf(gw_path, sizeof(gw_path), "%s/group-writable.bin", dir);
	snprintf(ww_path, sizeof(ww_path), "%s/world-writable.bin", dir);
	snprintf(nonroot_path, sizeof(nonroot_path), "%s/nonroot.bin", dir);

	const char payload[] = "TRUSTED-PAYLOAD";
	write_exact(reg_path, payload, sizeof(payload) - 1, 0644);
	assert(symlink(reg_path, sym_path) == 0);
	write_exact(gw_path, payload, sizeof(payload) - 1, 0664);
	write_exact(ww_path, payload, sizeof(payload) - 1, 0646);
	write_exact(nonroot_path, payload, sizeof(payload) - 1, 0600);

	/* 1. Symlink must be rejected with -ELOOP (O_NOFOLLOW). */
	uint8_t *buf = NULL;
	size_t len = 0;
	assert(gf_open_trusted_ro_file(sym_path, 4096, NULL) == -ELOOP);
	assert(gf3626_read_file(sym_path, &buf, &len, 4096) == -ELOOP);
	assert(buf == NULL);

	/* 2. Group/world writable files must be rejected with -EPERM. */
	assert(gf_open_trusted_ro_file(gw_path, 4096, NULL) == -EPERM);
	assert(gf3626_read_file(gw_path, &buf, &len, 4096) == -EPERM);
	assert(gf_open_trusted_ro_file(ww_path, 4096, NULL) == -EPERM);
	assert(gf3626_read_file(ww_path, &buf, &len, 4096) == -EPERM);

	/* 3. Non-root owner must be rejected with -EPERM; root-owned 0644 accepted. */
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

	unlink(sym_path);
	unlink(gw_path);
	unlink(ww_path);
	unlink(nonroot_path);
	unlink(reg_path);
	rmdir(dir);

	printf("PASS [trusted_file_boundaries]\n");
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

	/* Non-serve diagnostic mode still receives env (and relies on O_NOFOLLOW+root checks). */
	assert(strcmp(gf_resolve_env_path(false, "GF3626_TA_DIR", "/default"), "/tmp/attacker-ta") == 0);
	assert(strcmp(gf_resolve_env_path(false, "GF3626_HAL_SO", "/default"), "/tmp/attacker-hal.so") == 0);
	assert(gf_resolve_env_profile(false, "GF3626_PROFILE") == 7);

	unsetenv("GF3626_TA_DIR");
	unsetenv("GF3626_HAL_SO");
	unsetenv("GF3626_PROFILE");

	printf("PASS [serve_mode_env_lockdown]\n");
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
	snprintf(bak_path, sizeof(bak_path), "%s/tpl_0.bin.bak", tpl_dir);
	snprintf(src_path, sizeof(src_path), "%s/tpl_0.bin", tpl_dir);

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

	/* Confirm double-.bak rejection and safe no-op stop. */
	src_fd = open(src_path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW);
	assert(src_fd >= 0);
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

	printf("PASS [storage_backup_trunc_and_dir_owner]\n");
}
#endif

int main(void)
{
	test_hat_fail_closed();
	test_trusted_file_boundaries();
	test_serve_mode_env_lockdown();
	test_peer_exe_whitelist();
#ifdef TEST_WITH_STORAGE
	test_storage_backup_trunc_and_dir_owner();
#endif
	printf("ALL gf3626 security tests passed\n");
	return 0;
}
