/* SPDX-License-Identifier: LGPL-2.1-or-later */
/* Private QTEE FS (0x0a) and GPFS (0x7000) listeners for gf3626-qtee-worker.
 *
 * Hard boundary: every host file operation stays inside the private Linux
 * directory /var/lib/phonewave-fingerprint/templates (the systemd
 * StateDirectory=phonewave-fingerprint). Firmware persist paths (persist
 * partitions, /run/persist, RPMB block devices) are never opened.
 * Only bounded path metadata is logged, never file contents.
 * Wire definitions: Qualcomm minkipc libfsservice headers.
 */
#ifndef GF3626_STORAGE_H
#define GF3626_STORAGE_H

#include <dirent.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stddef.h>
/* Both SDK header families define these diagnostic macros. */
#undef MSGV
#undef MSGD
#include "fs_msg.h"
#include "gpfs_msg.h"

#define GF_STORAGE_TEMPLATES_ROOT "/var/lib/phonewave-fingerprint/templates"
#define GF_STORAGE_PARENT_DIR     "/var/lib/phonewave-fingerprint"
#define GF_STORAGE_FPDATA_DIR     "/data/vendor_de/0/fpdata"
#define GF_STORAGE_LIMIT          (4 * 1024 * 1024)
#define GF_STORAGE_MAX_FILES      64
#define GF_STORAGE_HANDLES        8
#define GF_STORAGE_NAME_LEN       160

struct gf_storage;
struct gf_storage_listener {
	struct qcomtee_object callback;
	struct qcomtee_object *memory;
	struct gf_storage *storage;
	size_t size;
	uint32_t id, is64;
};

struct gf_storage {
	struct qcomtee_object *root;
	struct qcomtee_object *registration;
	struct gf_storage_listener *listeners[2];
	pthread_t worker;
	atomic_int stopping;
	int started, initialized, dir_fd;
	int files[GF_STORAGE_HANDLES];
	unsigned char writable[GF_STORAGE_HANDLES];
	int last_errno;
};

static struct qcomtee_param gf_storage_qin(void *p, size_t n)
{
	return (struct qcomtee_param){ .attr = QCOMTEE_UBUF_INPUT, .ubuf = { p, n } };
}

static struct qcomtee_param gf_storage_qobj(struct qcomtee_object *o)
{
	return (struct qcomtee_param){ .attr = QCOMTEE_OBJREF_INPUT, .object = o };
}

static struct qcomtee_param gf_storage_qnew(void)
{
	return (struct qcomtee_param){ .attr = QCOMTEE_OBJREF_OUTPUT };
}

/* Safe filename component: 1..63 [A-Za-z0-9._-] chars, never dot-prefixed and
 * never containing "..", so neither "." nor ".." nor hidden files can pass. */
static bool gf_storage_safe_base(const char *s, size_t len)
{
	if (!s || !len || len >= 64 || s[0] == '.')
		return false;
	for (size_t i = 0; i < len; i++) {
		unsigned char c = (unsigned char)s[i];
		if (!((c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') ||
		      (c >= '0' && c <= '9') || c == '.' || c == '_' || c == '-'))
			return false;
		if (c == '.' && i + 1 < len && s[i + 1] == '.')
			return false;
	}
	return true;
}

/* Map an allowed TA path to a flat basename inside the private templates
 * directory. Returns 0 on success or -EACCES (errno set) otherwise.
 *  - /data/vendor_de/0/fpdata/<safe_base> -> <safe_base>
 *  - <safe_dir>/<safe_file> (relative, 2 segments) -> <safe_dir>__<safe_file>
 */
static int gf_storage_map_path(const char *path, char out[GF_STORAGE_NAME_LEN])
{
	static const char prefix[] = GF_STORAGE_FPDATA_DIR "/";
	int rc = -EACCES;

	if (!path || !memchr(path, '\0', TZ_CM_MAX_NAME_LEN))
		goto denied;
	if (!strncmp(path, prefix, sizeof(prefix) - 1)) {
		const char *base = path + sizeof(prefix) - 1;
		size_t len = strlen(base);
		if (!gf_storage_safe_base(base, len))
			goto denied;
		if (snprintf(out, GF_STORAGE_NAME_LEN, "%s", base) >= GF_STORAGE_NAME_LEN)
			goto denied;
		return 0;
	}
	if (path[0] && path[0] != '/') {
		const char *slash = strchr(path, '/');
		if (slash && slash != path && slash[1] && !strchr(slash + 1, '/')) {
			size_t dlen = (size_t)(slash - path);
			const char *file = slash + 1;
			size_t flen = strlen(file);
			if (!gf_storage_safe_base(path, dlen) ||
			    !gf_storage_safe_base(file, flen))
				goto denied;
			int n = snprintf(out, GF_STORAGE_NAME_LEN, "%.*s__%s",
					 (int)dlen, path, file);
			if (n < 0 || n >= GF_STORAGE_NAME_LEN)
				goto denied;
			return 0;
		}
	}
denied:
	errno = EACCES;
	return rc;
}

/* Escape non-printable bytes and log path metadata only (never contents). */
static void gf_storage_print_path(const char *path)
{
	for (size_t i = 0; i < TZ_CM_MAX_NAME_LEN && path[i]; i++) {
		unsigned char c = (unsigned char)path[i];
		if (c >= 32 && c < 127 && c != '"' && c != '\\')
			fputc(c, stderr);
		else
			fprintf(stderr, "\\x%02x", c);
	}
}

static void gf_storage_log(uint32_t id, uint32_t cmd, const char *path)
{
	fprintf(stderr, "gf3626-storage listener=%#x cmd=%#x path=\"", id, cmd);
	if (path)
		gf_storage_print_path(path);
	fputs("\"\n", stderr);
}

static int gf_storage_resolve(struct gf_storage_listener *l, uint32_t cmd,
			      const char *path, char out[GF_STORAGE_NAME_LEN])
{
	if (!gf_storage_map_path(path, out)) {
		gf_storage_log(l->id, cmd, path);
		return 0;
	}
	errno = EACCES;
	fprintf(stderr, "gf3626-storage denied listener=%#x cmd=%#x path=\"", l->id, cmd);
	if (path)
		gf_storage_print_path(path);
	fputs("\"\n", stderr);
	return -1;
}

static int gf_storage_check_fd(int fd, struct stat *st)
{
	if (fstat(fd, st))
		return -1;
	if (!S_ISREG(st->st_mode) || st->st_nlink != 1 ||
	    (st->st_mode & 077) || st->st_size < 0 || st->st_size > GF_STORAGE_LIMIT) {
		errno = EACCES;
		return -1;
	}
	return 0;
}

static int gf_storage_count_files(struct gf_storage *s)
{
	int scan = openat(s->dir_fd, ".", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
	if (scan < 0)
		return -1;
	DIR *dir = fdopendir(scan);
	if (!dir) {
		close(scan);
		return -1;
	}
	int count = 0;
	struct dirent *e;
	while ((e = readdir(dir)))
		if (e->d_name[0] != '.')
			count++;
	closedir(dir);
	return count;
}

/* Open a mapped flat basename with O_NOFOLLOW, regular-file and size checks.
 * New files are created atomically within the file-count bound at 0600. */
static int gf_storage_open_mapped(struct gf_storage *s, const char *name, int flags)
{
	if ((flags & ~(O_ACCMODE | O_CREAT | O_TRUNC | O_APPEND | O_EXCL)) ||
	    (flags & O_ACCMODE) == O_ACCMODE ||
	    ((flags & (O_TRUNC | O_APPEND)) && (flags & O_ACCMODE) == O_RDONLY)) {
		errno = EINVAL;
		return -1;
	}
	int access = (flags & (O_ACCMODE | O_APPEND)) | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK;
	int fd = openat(s->dir_fd, name, access, 0600);
	if (fd >= 0 && (flags & (O_CREAT | O_EXCL)) == (O_CREAT | O_EXCL)) {
		close(fd);
		errno = EEXIST;
		return -1;
	}
	if (fd < 0 && errno == ENOENT && (flags & O_CREAT)) {
		int count = gf_storage_count_files(s);
		if (count < 0)
			return -1;
		if (count >= GF_STORAGE_MAX_FILES) {
			errno = ENOSPC;
			return -1;
		}
		fd = openat(s->dir_fd, name,
			    (flags & (O_ACCMODE | O_APPEND)) | O_CREAT | O_EXCL |
			    O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK, 0600);
	}
	if (fd < 0)
		return -1;
	struct stat st;
	if (gf_storage_check_fd(fd, &st) || ((flags & O_TRUNC) && ftruncate(fd, 0))) {
		int saved = errno;
		close(fd);
		errno = saved;
		return -1;
	}
	return fd;
}

static int gf_storage_fd(struct gf_storage *s, int handle)
{
	if (handle < 100 || handle >= 100 + GF_STORAGE_HANDLES ||
	    s->files[handle - 100] < 0) {
		errno = EBADF;
		return -1;
	}
	return s->files[handle - 100];
}

static void gf_storage_stat_fill(tz_stat_t *o, const struct stat *st)
{
	memset(o, 0, sizeof(*o));
	o->st_mode = st->st_mode;
	o->st_nlink = 1;
	o->st_size = st->st_size;
	o->st_blksize = st->st_blksize;
	o->st_blocks = st->st_blocks;
}

static int gf_storage_unlink(struct gf_storage *s, const char *name)
{
	int fd = openat(s->dir_fd, name, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK);
	if (fd < 0)
		return -1;
	struct stat st;
	int ret = gf_storage_check_fd(fd, &st);
	int saved = errno;
	close(fd);
	errno = saved;
	if (ret)
		return -1;
	if (unlinkat(s->dir_fd, name, 0))
		return -1;
	return fsync(s->dir_fd);
}

static int gf_storage_verify_existing(struct gf_storage *s, const char *name, bool allow_missing)
{
	int fd = openat(s->dir_fd, name, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK);
	if (fd < 0) {
		if (allow_missing && errno == ENOENT)
			return 0;
		return -1;
	}
	struct stat st;
	int ret = gf_storage_check_fd(fd, &st);
	int saved = errno;
	close(fd);
	errno = saved;
	return ret;
}

static int gf_storage_rename(struct gf_storage *s, const char *from, const char *to)
{
	if (gf_storage_verify_existing(s, from, false) ||
	    gf_storage_verify_existing(s, to, true))
		return -1;
	if (renameat(s->dir_fd, from, s->dir_fd, to))
		return -1;
	return fsync(s->dir_fd);
}

static int gf_storage_fs(struct gf_storage_listener *l)
{
	struct gf_storage *s = l->storage;
	unsigned char req[FILE_SERVICE_BUF_LEN];
	void *mem = qcomtee_memory_object_addr(l->memory);
	memcpy(req, mem, sizeof(req));
	uint32_t cmd;
	memcpy(&cmd, req, 4);
	memset(mem, 0, l->size);
	memcpy(mem, &cmd, 4);
	int ret = -1;
	size_t result_offset = 4;
	errno = 0;

	switch (cmd) {
	case TZ_FS_MSG_CMD_FILE_OPEN: {
		const tz_file_open_req_t *r = (const void *)req;
		char name[GF_STORAGE_NAME_LEN];
		if (gf_storage_resolve(l, cmd, r->pathname, name))
			break;
		int slot = 0;
		while (slot < GF_STORAGE_HANDLES && s->files[slot] >= 0)
			slot++;
		if (slot == GF_STORAGE_HANDLES) {
			errno = EMFILE;
			break;
		}
		int fd = gf_storage_open_mapped(s, name, r->flags);
		if (fd >= 0) {
			s->files[slot] = fd;
			s->writable[slot] = (r->flags & O_ACCMODE) != O_RDONLY;
			ret = slot + 100;
		}
		break;
	}
	case TZ_FS_MSG_CMD_FILE_CLOSE: {
		const tz_file_close_req_t *r = (const void *)req;
		int fd = gf_storage_fd(s, r->fd);
		if (fd < 0)
			break;
		ret = s->writable[r->fd - 100] ? fsync(fd) : 0;
		int saved = errno;
		if (close(fd) && !ret) {
			ret = -1;
			saved = errno;
		}
		s->files[r->fd - 100] = -1;
		if (!ret && fsync(s->dir_fd)) {
			ret = -1;
			saved = errno;
		}
		errno = saved;
		break;
	}
	case TZ_FS_MSG_CMD_FILE_LSEEK: {
		const tz_file_lseek_req_t *r = (const void *)req;
		int fd = gf_storage_fd(s, r->fildes);
		if (fd < 0)
			break;
		struct stat st;
		int64_t base;
		if (r->whence == SEEK_SET) {
			base = 0;
		} else if (r->whence == SEEK_CUR) {
			off_t cur = lseek(fd, 0, SEEK_CUR);
			base = cur;
		} else if (r->whence == SEEK_END && !gf_storage_check_fd(fd, &st)) {
			base = st.st_size;
		} else {
			if (!errno || errno == EBADF || errno == EINVAL)
				errno = EINVAL;
			break;
		}
		int64_t pos = base + (int64_t)r->offset;
		if (base < 0 || pos < 0 || pos > GF_STORAGE_LIMIT) {
			errno = EINVAL;
			break;
		}
		off_t got = lseek(fd, (off_t)pos, SEEK_SET);
		if (got >= 0)
			ret = (int)got;
		break;
	}
	case TZ_FS_MSG_CMD_FILE_READ: {
		const tz_file_read_req_t *r = (const void *)req;
		tz_file_read_rsp_t *o = (void *)mem;
		result_offset = offsetof(tz_file_read_rsp_t, ret);
		int fd = gf_storage_fd(s, r->fd);
		if (fd < 0)
			break;
		if (r->count > sizeof(o->buf)) {
			errno = EINVAL;
			break;
		}
		ssize_t n;
		do { n = read(fd, o->buf, r->count); } while (n < 0 && errno == EINTR);
		if (n >= 0)
			ret = (int)n;
		break;
	}
	case TZ_FS_MSG_CMD_FILE_WRITE: {
		const tz_file_write_req_t *r = (const void *)req;
		int fd = gf_storage_fd(s, r->fd);
		if (fd < 0)
			break;
		if (!s->writable[r->fd - 100]) {
			errno = EBADF;
			break;
		}
		struct stat st;
		if (gf_storage_check_fd(fd, &st))
			break;
		off_t pos = lseek(fd, 0, SEEK_CUR);
		if (pos < 0)
			break;
		if ((fcntl(fd, F_GETFL) & O_APPEND) && st.st_size > pos)
			pos = st.st_size;
		if (r->count > sizeof(r->buf) || pos > GF_STORAGE_LIMIT ||
		    r->count > (uint64_t)(GF_STORAGE_LIMIT - pos)) {
			errno = EFBIG;
			break;
		}
		ssize_t n;
		do { n = write(fd, r->buf, r->count); } while (n < 0 && errno == EINTR);
		if (n >= 0)
			ret = (int)n;
		break;
	}
	case TZ_FS_MSG_CMD_FILE_SYNC: {
		const tz_file_sync_req_t *r = (const void *)req;
		int fd = gf_storage_fd(s, r->fd);
		if (fd >= 0)
			ret = fsync(fd);
		break;
	}
	case TZ_FS_MSG_CMD_FILE_FSTAT: {
		const tz_file_fstat_req_t *r = (const void *)req;
		tz_file_fstat_rsp_t *o = (void *)mem;
		result_offset = offsetof(tz_file_fstat_rsp_t, ret);
		int fd = gf_storage_fd(s, r->filedes);
		struct stat st;
		if (fd >= 0 && !gf_storage_check_fd(fd, &st)) {
			gf_storage_stat_fill((tz_stat_t *)(void *)&o->buf, &st);
			ret = 0;
		}
		break;
	}
	case TZ_FS_MSG_CMD_FILE_LSTAT: {
		const tz_file_lstat_req_t *r = (const void *)req;
		tz_file_lstat_rsp_t *o = (void *)mem;
		result_offset = offsetof(tz_file_lstat_rsp_t, ret);
		char name[GF_STORAGE_NAME_LEN];
		if (gf_storage_resolve(l, cmd, r->path, name))
			break;
		int fd = openat(s->dir_fd, name, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK);
		struct stat st;
		if (fd >= 0) {
			ret = gf_storage_check_fd(fd, &st);
			if (!ret)
				gf_storage_stat_fill((tz_stat_t *)(void *)&o->buf, &st);
			int saved = errno;
			close(fd);
			errno = saved;
		}
		break;
	}
	case TZ_FS_MSG_CMD_FILE_REMOVE:
	case TZ_FS_MSG_CMD_FILE_UNLINK: {
		const tz_file_unlink_req_t *r = (const void *)req;
		char name[GF_STORAGE_NAME_LEN];
		if (gf_storage_resolve(l, cmd, r->pathname, name))
			break;
		ret = gf_storage_unlink(s, name);
		break;
	}
	case TZ_FS_MSG_CMD_FILE_RENAME: {
		const tz_file_rename_req_t *r = (const void *)req;
		char from[GF_STORAGE_NAME_LEN], to[GF_STORAGE_NAME_LEN];
		if (gf_storage_resolve(l, cmd, r->oldfilename, from))
			break;
		if (gf_storage_resolve(l, cmd, r->newfilename, to))
			break;
		ret = gf_storage_rename(s, from, to);
		break;
	}
	case TZ_FS_MSG_CMD_FILE_MKDIR: {
		const tz_file_mkdir_req_t *r = (const void *)req;
		if (memchr(r->pathname, '\0', TZ_CM_MAX_NAME_LEN) &&
		    (!strcmp(r->pathname, GF_STORAGE_FPDATA_DIR) ||
		     !strcmp(r->pathname, GF_STORAGE_FPDATA_DIR "/"))) {
			gf_storage_log(l->id, cmd, r->pathname);
			ret = 0;
		} else {
			errno = EACCES;
			fprintf(stderr, "gf3626-storage denied listener=%#x cmd=%#x path=\"",
				l->id, cmd);
			gf_storage_print_path(r->pathname);
			fputs("\"\n", stderr);
		}
		break;
	}
	case TZ_FS_MSG_CMD_FILE_GET_ERRNO:
		ret = s->last_errno;
		break;
	default:
		fprintf(stderr, "gf3626-storage unsupported FS command=%#x\n", cmd);
		errno = ENOSYS;
		break;
	}
	if (ret < 0)
		s->last_errno = errno ? errno : EIO;
	memcpy((char *)mem + result_offset, &ret, 4);
	if (ret < 0)
		fprintf(stderr, "gf3626-storage FS cmd=%#x ret=%d errno=%d\n",
			cmd, ret, s->last_errno);
	explicit_bzero(req, sizeof(req));
	return 0;
}

/* Backup of an existing private blob before GPFS overwrite. */
static int gf_storage_backup(struct gf_storage *s, int source, const char *name)
{
	size_t nlen = strlen(name);
	if ((nlen >= 4 && strcmp(name + nlen - 4, ".bak") == 0) ||
	    strstr(name, ".bak.bak")) {
		errno = EINVAL;
		return -1;
	}
	char backup[GF_STORAGE_NAME_LEN];
	int n = snprintf(backup, sizeof(backup), "%s.bak", name);
	if (n < 0 || n >= (int)sizeof(backup)) {
		errno = ENAMETOOLONG;
		return -1;
	}
	int target = gf_storage_open_mapped(s, backup, O_RDWR | O_CREAT | O_TRUNC);
	if (target < 0)
		return -1;
	uint8_t buffer[4096];
	off_t offset = 0;
	int ret = 0;
	for (;;) {
		ssize_t count = pread(source, buffer, sizeof(buffer), offset);
		if (count < 0 && errno == EINTR)
			continue;
		if (count < 0) { ret = -1; break; }
		if (!count) break;
		ssize_t written = 0;
		while (written < count) {
			ssize_t w = pwrite(target, buffer + written,
					   (size_t)(count - written), offset + written);
			if (w < 0 && errno == EINTR)
				continue;
			if (w <= 0) { ret = -1; break; }
			written += w;
		}
		if (ret)
			break;
		offset += count;
	}
	explicit_bzero(buffer, sizeof(buffer));
	if (!ret && (ftruncate(target, offset) || fsync(target) || fsync(s->dir_fd)))
		ret = -1;
	int saved = errno;
	close(target);
	errno = saved;
	return ret;
}

/* GPFS: legacy 0..3 and data/persist 4..11 map by cmd % 4 to read/write/
 * remove/rename; 12 is GPFS_VERSION. Error responses carry positive errno. */
struct gf_storage_gp_cleanup {
	unsigned char *req;
	size_t size;
	int fd;
};

static void gf_storage_gp_cleanup_run(void *arg)
{
	struct gf_storage_gp_cleanup *gc = arg;
	if (gc->fd >= 0) {
		close(gc->fd);
		gc->fd = -1;
	}
	if (gc->req) {
		explicit_bzero(gc->req, gc->size);
		free(gc->req);
		gc->req = NULL;
	}
}

static int gf_storage_gp(struct gf_storage_listener *l)
{
	int old_cancel = 0;
	(void)pthread_setcancelstate(PTHREAD_CANCEL_DISABLE, &old_cancel);
	struct gf_storage *s = l->storage;
	void *mem = qcomtee_memory_object_addr(l->memory);
	size_t size = l->size;
	if (size < 4) {
		(void)pthread_setcancelstate(old_cancel, NULL);
		return 2;
	}
	uint32_t cmd;
	memcpy(&cmd, mem, 4);
	if (cmd == TZ_GPFS_MSG_CMD_GPFS_VERSION) {
		memset(mem, 0, size);
		tz_gpfile_version_rsp_t *o = (void *)mem;
		o->cmd_id = (tz_gpfs_msg_cmd_type)cmd;
		o->version = 2;
		o->err = 0;
		(void)pthread_setcancelstate(old_cancel, NULL);
		return 0;
	}
	if (cmd > 11 || size < sizeof(tz_gpfile_write_req_t)) {
		fprintf(stderr, "gf3626-storage unsupported GPFS cmd=%#x size=%zu\n", cmd, size);
		(void)pthread_setcancelstate(old_cancel, NULL);
		return 2;
	}
	struct gf_storage_gp_cleanup gc = { .req = NULL, .size = size, .fd = -1 };
	unsigned char *req = malloc(size);
	if (!req) {
		(void)pthread_setcancelstate(old_cancel, NULL);
		return 2;
	}
	gc.req = req;
	pthread_cleanup_push(gf_storage_gp_cleanup_run, &gc);
	memcpy(req, mem, size);
	memset(mem, 0, size);
	memcpy(mem, &cmd, 4);

	uint32_t op = cmd % 4;
	int fd = -1, ret = -1;
	errno = 0;
	int32_t log_offset = 0;
	uint32_t log_count = 0;
	size_t log_cap = 0;
	char name[GF_STORAGE_NAME_LEN], to_name[GF_STORAGE_NAME_LEN];
	if (gf_storage_resolve(l, cmd, (const char *)req + 4, name))
		goto done;

	if (op == 0 || op == 1) {
		const tz_gpfile_read_req_t *r = (const void *)req;
		size_t cap = op ? sizeof(((const tz_gpfile_write_req_t *)0)->buf) :
				 sizeof(((const tz_gpfile_read_rsp_t *)0)->buf);
		size_t data_off = op ? offsetof(tz_gpfile_write_req_t, buf) :
				   offsetof(tz_gpfile_read_rsp_t, buf);
		log_offset = r->offset;
		log_count = r->count;
		log_cap = cap;
		if (r->offset < 0 || (uint64_t)r->offset > GF_STORAGE_LIMIT ||
		    data_off >= size) {
			errno = EINVAL;
			goto done;
		}
		size_t max_count = cap;
		if (size - data_off < max_count)
			max_count = size - data_off;
		/* QTEE chunks large templates after num_bytes_*: serve at most one
		 * request-buffer chunk (and the 4 MiB per-file remainder). */
		uint32_t count = r->count;
		if ((uint64_t)count > max_count)
			count = (uint32_t)max_count;
		uint64_t remaining = GF_STORAGE_LIMIT - (uint64_t)r->offset;
		if (!remaining && r->count) {
			errno = EFBIG;
			goto done;
		}
		if ((uint64_t)count > remaining)
			count = (uint32_t)remaining;
		fd = gf_storage_open_mapped(s, name, op ? (O_RDWR | O_CREAT) : O_RDONLY);
		gc.fd = fd;
		if (fd < 0)
			goto done;
		uint32_t moved = 0;
		if (op == 1) {
			const tz_gpfile_write_req_t *w = (const void *)req;
			if (w->backup && gf_storage_backup(s, fd, name))
				goto done;
			while (moved < count) {
				ssize_t n = pwrite(fd, w->buf + moved, count - moved,
						   (off_t)r->offset + moved);
				if (n < 0 && errno == EINTR)
					continue;
				if (n <= 0)
					goto done;
				moved += (uint32_t)n;
			}
			if (fsync(fd) || fsync(s->dir_fd))
				goto done;
			((tz_gpfile_write_rsp_t *)(void *)mem)->num_bytes_written = moved;
		} else {
			tz_gpfile_read_rsp_t *o = (void *)mem;
			while (moved < count) {
				ssize_t n = pread(fd, o->buf + moved, count - moved,
						  (off_t)r->offset + moved);
				if (n < 0 && errno == EINTR)
					continue;
				if (n < 0)
					goto done;
				if (!n)
					break;
				moved += (uint32_t)n;
			}
			o->num_bytes_read = moved;
		}
		ret = 0;
	} else if (op == 2) {
		ret = gf_storage_unlink(s, name);
	} else {
		const tz_gpfile_rename_req_t *r = (const void *)req;
		if (gf_storage_resolve(l, cmd, r->to, to_name))
			goto done;
		ret = gf_storage_rename(s, name, to_name);
	}
done:
	int error = ret ? (errno ? errno : EIO) : 0;
	((tz_gpfile_err_rsp_t *)(void *)mem)->err = error;
	if (error)
		fprintf(stderr, "gf3626-storage GPFS cmd=%#x error=%d offset=%d count=%u cap=%zu size=%zu\n",
			cmd, error, log_offset, log_count, log_cap, size);
	pthread_cleanup_pop(1);
	(void)pthread_setcancelstate(old_cancel, NULL);
	return 0;
}

static qcomtee_result_t gf_storage_dispatch(struct qcomtee_object *object,
					 qcomtee_op_t op, struct qcomtee_param *p,
					 int n)
{
	if (op == 1 && !n)
		return 0;
	if (op || n != 6 || p[0].attr != QCOMTEE_UBUF_OUTPUT ||
	    p[1].attr != QCOMTEE_UBUF_OUTPUT || p[1].ubuf.size < 4)
		return 2;
	for (int i = 2; i < 6; i++)
		if (p[i].attr != QCOMTEE_OBJREF_OUTPUT)
			return 2;
	struct gf_storage_listener *l =
		container_of(object, struct gf_storage_listener, callback);
	int old_cancel = 0;
	(void)pthread_setcancelstate(PTHREAD_CANCEL_DISABLE, &old_cancel);
	int ret = l->id == FILE_SERVICE_ID ? gf_storage_fs(l) : gf_storage_gp(l);
	(void)pthread_setcancelstate(old_cancel, NULL);
	/* Output buffers have a capacity but no address; memory object holds
	 * the reply and l->is64 must stay alive through SUPPL_SEND. */
	p[0].ubuf.addr = NULL;
	p[0].ubuf.size = 0;
	l->is64 = 1;
	p[1].ubuf.addr = &l->is64;
	p[1].ubuf.size = 4;
	for (int i = 2; i < 6; i++)
		p[i].object = NULL;
	return (qcomtee_result_t)ret;
}

static int gf_storage_supported(qcomtee_op_t op)
{
	return op <= 1 || op == QCOMTEE_OBJREF_OP_RELEASE;
}

static void gf_storage_release(struct qcomtee_object *o)
{
	struct gf_storage_listener *l =
		container_of(o, struct gf_storage_listener, callback);
	if (l->memory) {
		explicit_bzero(qcomtee_memory_object_addr(l->memory), l->size);
		qcomtee_memory_object_release(l->memory);
	}
	free(l);
}

static void gf_storage_error(struct qcomtee_object *o, int e)
{
	(void)o;
	if (e)
		fprintf(stderr, "gf3626-storage callback error=%d\n", e);
}

static struct qcomtee_object_ops gf_storage_ops = {
	.release = gf_storage_release,
	.dispatch = gf_storage_dispatch,
	.error = gf_storage_error,
	.supported = gf_storage_supported,
};

static void *gf_storage_worker(void *arg)
{
	struct gf_storage *s = arg;
	while (!atomic_load(&s->stopping)) {
		pthread_testcancel();
		if (qcomtee_object_process_one(s->root))
			break;
	}
	return NULL;
}

/* Call after the TA is unloaded so QTEE is not using the listeners. */
static void gf_storage_stop(struct gf_storage *s)
{
	if (!s->initialized)
		return;
	atomic_store(&s->stopping, 1);
	if (s->registration) {
		qcomtee_object_refs_dec(s->registration);
		s->registration = NULL;
	}
	if (s->started) {
		pthread_cancel(s->worker);
		pthread_join(s->worker, NULL);
		s->started = 0;
	}
	for (int i = 0; i < 2; i++) {
		if (s->listeners[i]) {
			qcomtee_object_refs_dec(&s->listeners[i]->callback);
			s->listeners[i] = NULL;
		}
	}
	for (int i = 0; i < GF_STORAGE_HANDLES; i++) {
		if (s->files[i] >= 0) {
			close(s->files[i]);
			s->files[i] = -1;
		}
	}
	if (s->dir_fd >= 0) {
		close(s->dir_fd);
		s->dir_fd = -1;
	}
	s->initialized = 0;
}

static int gf_storage_open_dir(const char *path, int create)
{
	if (create && mkdir(path, 0700) && errno != EEXIST)
		return -1;
	int fd = open(path, O_RDONLY | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW);
	if (fd < 0)
		return -1;
	struct stat st;
	if (fstat(fd, &st) || !S_ISDIR(st.st_mode) || st.st_uid != 0 || (st.st_mode & 077)) {
		close(fd);
		errno = EACCES;
		return -1;
	}
	return fd;
}

/* Start the private storage listeners. If the private templates directory
 * cannot be created/opened (e.g. non-root read-only probe without systemd
 * StateDirectory), log the error and return 0 with listeners disabled so
 * probe/open still proceed. Never touches persist or RPMB paths. */
static int gf_storage_start(struct gf_storage *s, struct qcomtee_object *root,
			    struct qcomtee_object *env)
{
	memset(s, 0, sizeof(*s));
	s->dir_fd = -1;
	for (int i = 0; i < GF_STORAGE_HANDLES; i++)
		s->files[i] = -1;

	if (mkdir(GF_STORAGE_PARENT_DIR, 0700) && errno != EEXIST)
		fprintf(stderr, "gf3626-storage: mkdir %s: %s\n",
			GF_STORAGE_PARENT_DIR, strerror(errno));
	if (mkdir(GF_STORAGE_TEMPLATES_ROOT, 0700) && errno != EEXIST) {
		fprintf(stderr, "gf3626-storage: mkdir %s failed: %s; listeners disabled\n",
			GF_STORAGE_TEMPLATES_ROOT, strerror(errno));
		return 0;
	}
	s->dir_fd = gf_storage_open_dir(GF_STORAGE_TEMPLATES_ROOT, 1);
	if (s->dir_fd < 0) {
		fprintf(stderr, "gf3626-storage: open %s failed: %s; listeners disabled\n",
			GF_STORAGE_TEMPLATES_ROOT, strerror(errno));
		return 0;
	}

	s->root = root;
	atomic_init(&s->stopping, 0);
	s->initialized = 1;
	uint32_t id = 87;
	struct qcomtee_param args[] = { gf_storage_qin(&id, sizeof(id)), gf_storage_qnew() };
	qcomtee_result_t status = UINT32_MAX;
	if (qcomtee_object_invoke(env, 0, args, 2, &status) || status || !args[1].object) {
		fprintf(stderr, "gf3626-storage: open IRegisterListenerCBO failed status=%d\n",
			(int32_t)status);
		goto fail;
	}
	s->registration = args[1].object;
	if (pthread_create(&s->worker, NULL, gf_storage_worker, s)) {
		perror("gf3626-storage: pthread_create");
		goto fail;
	}
	s->started = 1;

	for (int i = 0; i < 2; i++) {
		struct gf_storage_listener *l = calloc(1, sizeof(*l));
		if (!l)
			goto fail;
		l->storage = s;
		l->id = i ? GPFILE_SERVICE_ID : FILE_SERVICE_ID;
		l->size = i ? GPFILE_SERVICE_BUF_LEN : FILE_SERVICE_BUF_LEN;
		if (qcomtee_object_cb_init(&l->callback, &gf_storage_ops, root)) {
			free(l);
			goto fail;
		}
		s->listeners[i] = l;
		if (qcomtee_memory_object_alloc(l->size, root, &l->memory))
			goto fail;
		memset(qcomtee_memory_object_addr(l->memory), 0, l->size);
		/* A successful invoke hands one reference to QTEE. */
		qcomtee_object_refs_inc(&l->callback);
		struct qcomtee_param reg[] = {
			gf_storage_qin(&l->id, sizeof(l->id)),
			gf_storage_qobj(&l->callback),
			gf_storage_qobj(l->memory),
		};
		status = UINT32_MAX;
		int r = qcomtee_object_invoke(s->registration, 0, reg, 3, &status);
		fprintf(stderr, "gf3626-storage: register listener %#x transport=%d service=%d\n",
			l->id, r, (int32_t)status);
		if (r)
			qcomtee_object_refs_dec(&l->callback);
		if (r || status)
			goto fail;
	}
	return 0;
fail:
	gf_storage_stop(s);
	return -1;
}

#endif /* GF3626_STORAGE_H */
