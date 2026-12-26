/* SPDX-License-Identifier: LGPL-2.1-or-later */
/* Defensive security boundary helpers for gf3626-worker / gf3626-qtee-worker. */
#ifndef GF3626_SECURITY_H
#define GF3626_SECURITY_H

#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#define GF_ALLOWED_HELPER_EXE "/usr/lib/phonewave-fingerprint/helper"
#define GF_ALLOWED_QTEE_EXE   "/usr/lib/phonewave-fingerprint/gf3626-qtee-worker"
#define GF_ALLOWED_WORKER_EXE "/usr/lib/phonewave-fingerprint/gf3626-worker"

static inline const char *gf_resolve_env_path(bool serve_mode,
					      const char *env_name,
					      const char *fallback)
{
	const char *val = getenv(env_name);
	if (!val || !*val)
		return fallback;
	if (serve_mode) {
		fprintf(stderr,
			"gf3626-worker: ignoring %s override in resident serve mode\n",
			env_name);
		return fallback;
	}
	return val;
}

static inline int gf_resolve_env_profile(bool serve_mode, const char *env_name)
{
	const char *val = getenv(env_name);
	if (!val || !*val)
		return 0;
	if (serve_mode) {
		fprintf(stderr,
			"gf3626-worker: ignoring %s override in resident serve mode\n",
			env_name);
		return 0;
	}
	return atoi(val);
}

static inline bool gf_allow_profile_fallback(bool serve_mode,
					     int current_profile,
					     const char *env_name)
{
	if (current_profile != 0)
		return false;
	if (serve_mode)
		return true;
	const char *val = getenv(env_name);
	return !val || !*val;
}

/* Open a trusted read-only regular file owned by root and not group/world writable. */
static inline int gf_open_trusted_ro_file(const char *path, size_t max_size,
					  struct stat *st_out)
{
	int fd = open(path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK);
	if (fd < 0)
		return -errno;
	struct stat st;
	if (fstat(fd, &st) < 0) {
		int err = -errno;
		close(fd);
		return err;
	}
	if (!S_ISREG(st.st_mode)) {
		close(fd);
		return -EINVAL;
	}
	if (st.st_uid != 0 || (st.st_mode & 0022) != 0) {
		close(fd);
		return -EPERM;
	}
	if (st.st_size <= 0 || (size_t)st.st_size > max_size) {
		close(fd);
		return -EINVAL;
	}
	if (st_out)
		*st_out = st;
	return fd;
}

static inline bool gf_exe_path_has_deleted_suffix(const char *path)
{
	static const char suffix[] = " (deleted)";
	size_t len = strlen(path);
	size_t slen = sizeof(suffix) - 1;
	return len >= slen && strcmp(path + len - slen, suffix) == 0;
}

static inline bool gf_exe_path_is_allowed(const char *peer_exe, const char *self_exe)
{
	if (!peer_exe || !peer_exe[0] || peer_exe[0] != '/')
		return false;
	if (gf_exe_path_has_deleted_suffix(peer_exe))
		return false;
	if (self_exe && self_exe[0] == '/' &&
	    !gf_exe_path_has_deleted_suffix(self_exe) &&
	    strcmp(peer_exe, self_exe) == 0)
		return true;
	return strcmp(peer_exe, GF_ALLOWED_HELPER_EXE) == 0 ||
	       strcmp(peer_exe, GF_ALLOWED_QTEE_EXE) == 0 ||
	       strcmp(peer_exe, GF_ALLOWED_WORKER_EXE) == 0;
}

static inline bool gf_peer_exe_allowed(pid_t pid)
{
	if (pid <= 1)
		return false;
	char self_exe[PATH_MAX];
	ssize_t sn = readlink("/proc/self/exe", self_exe, sizeof(self_exe) - 1);
	if (sn <= 0 || (size_t)sn >= sizeof(self_exe) - 1)
		return false;
	self_exe[sn] = '\0';

	char link_path[64];
	int ln = snprintf(link_path, sizeof(link_path), "/proc/%ld/exe", (long)pid);
	if (ln <= 0 || (size_t)ln >= sizeof(link_path))
		return false;

	char peer_exe[PATH_MAX];
	ssize_t pn = readlink(link_path, peer_exe, sizeof(peer_exe) - 1);
	if (pn <= 0 || (size_t)pn >= sizeof(peer_exe) - 1)
		return false;
	peer_exe[pn] = '\0';

	return gf_exe_path_is_allowed(peer_exe, self_exe);
}

#ifdef GOODIX_AUTHORIZATION_H
/* Strictly fail-closed hardware Gatekeeper HAT acquisition for QTEE mode.
 * Never synthesizes or downgrades to an unsigned/version-0 HAT. */
static inline int gf_authorize_qtee_token(uint64_t challenge,
					  uint8_t hat_out[69],
					  const char **stage_out)
{
	explicit_bzero(hat_out, 69);
	if (!challenge) {
		if (stage_out)
			*stage_out = "challenge_missing";
		return -EPROTO;
	}
	if (!authorization_available()) {
		if (stage_out)
			*stage_out = "authorization_unavailable";
		fprintf(stderr,
			"gf3626-worker: hardware gatekeeper socket %s unavailable; "
			"refusing unauthorized enrollment (enable CONFIG_QCOM_QSEECOM_APP "
			"and hardware gatekeeper broker)\n",
			GOODIX_AUTH_SOCKET);
		explicit_bzero(hat_out, 69);
		return -ENOKEY;
	}
	if (stage_out)
		*stage_out = "authorization_service";
	int rc = worker_authorize(NULL, challenge, hat_out);
	if (rc)
		explicit_bzero(hat_out, 69);
	return rc;
}
#endif

#endif /* GF3626_SECURITY_H */
