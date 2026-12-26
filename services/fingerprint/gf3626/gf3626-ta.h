/* SPDX-License-Identifier: LGPL-2.1-or-later */
/* Assemble a signed QTEE trusted application from the PIL segments a stock
 * firmware partition carries: <name>.b00 is the ELF64 header and every
 * program header's segment is <name>.bNN (the Goodix gfbixi/b0x layout, same
 * as goodix/build.py --assemble-only for the NX809J goodixfp64 TA). Segments
 * may overlap where they carry identical bytes; a conflicting overlap is
 * rejected. Nothing here is device specific; test-assemble.c covers it. */
#ifndef GF3626_TA_H
#define GF3626_TA_H

#include <elf.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#define GF3626_TA_MAX_SIZE	(16u * 1024u * 1024u)

static int gf3626_read_file(const char *path, uint8_t **out, size_t *out_len, size_t max)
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
	if (st.st_size <= 0 || (size_t)st.st_size > max) {
		close(fd);
		return -EINVAL;
	}
	size_t size = (size_t)st.st_size, got = 0;
	uint8_t *buf = malloc(size);
	if (!buf) {
		close(fd);
		return -ENOMEM;
	}
	while (got < size) {
		ssize_t n = read(fd, buf + got, size - got);
		if (n < 0 && errno == EINTR)
			continue;
		if (n <= 0) {
			explicit_bzero(buf, size);
			free(buf);
			close(fd);
			return -EIO;
		}
		got += (size_t)n;
	}
	close(fd);
	*out = buf;
	*out_len = size;
	return 0;
}

/* Returns 0 and a malloc'd ELF in *out; negative errno otherwise. */
static int gf3626_assemble_ta(const char *dir, const char *name, uint8_t **out, size_t *out_len)
{
	char path[PATH_MAX];
	snprintf(path, sizeof(path), "%s/%s.b00", dir, name);
	uint8_t *header = NULL;
	size_t hlen = 0;
	int rc = gf3626_read_file(path, &header, &hlen, GF3626_TA_MAX_SIZE);
	if (rc) {
		snprintf(path, sizeof(path), "%s/%s.elf", dir, name);
		return gf3626_read_file(path, out, out_len, GF3626_TA_MAX_SIZE);
	}
	if (hlen < sizeof(Elf64_Ehdr) || memcmp(header, ELFMAG, SELFMAG) ||
	    header[EI_CLASS] != ELFCLASS64 || header[EI_DATA] != ELFDATA2LSB) {
		explicit_bzero(header, hlen);
		free(header);
		return -EINVAL;
	}
	const Elf64_Ehdr *eh = (const Elf64_Ehdr *)header;
	if (eh->e_phentsize != sizeof(Elf64_Phdr) || eh->e_phnum < 1 || eh->e_phnum > 32 ||
	    eh->e_phoff > hlen || (size_t)eh->e_phnum * sizeof(Elf64_Phdr) > hlen - eh->e_phoff) {
		explicit_bzero(header, hlen);
		free(header);
		return -EINVAL;
	}
	Elf64_Phdr ph[32];
	uint16_t phnum = eh->e_phnum;
	memcpy(ph, header + eh->e_phoff, (size_t)phnum * sizeof(Elf64_Phdr));
	explicit_bzero(header, hlen);
	free(header);
	uint8_t *seg[32] = { 0 };
	size_t seg_len[32] = { 0 }, total = 0;
	rc = 0;
	for (uint16_t i = 0; i < phnum; i++) {
		if (ph[i].p_offset > GF3626_TA_MAX_SIZE ||
		    ph[i].p_filesz > GF3626_TA_MAX_SIZE - ph[i].p_offset) {
			rc = -EINVAL;
			break;
		}
		char spath[PATH_MAX];
		snprintf(spath, sizeof(spath), "%s/%s.b%02u", dir, name, i);
		rc = gf3626_read_file(spath, &seg[i], &seg_len[i], GF3626_TA_MAX_SIZE);
		if (rc)
			break;
		if (seg_len[i] != ph[i].p_filesz) {
			rc = -EINVAL;
			break;
		}
		size_t end = (size_t)ph[i].p_offset + seg_len[i];
		if (end > total)
			total = end;
	}
	/* Overlaps are allowed only where the segments carry identical bytes. */
	for (uint16_t i = 0; !rc && i < phnum; i++) {
		for (uint16_t j = 0; j < i; j++) {
			size_t a = ph[i].p_offset, b = ph[j].p_offset;
			size_t abeg = a > b ? a : b;
			size_t aend = a + seg_len[i] < b + seg_len[j] ? a + seg_len[i] : b + seg_len[j];
			if (abeg < aend &&
			    memcmp(seg[i] + (abeg - a), seg[j] + (abeg - b), aend - abeg)) {
				rc = -EINVAL;
				break;
			}
		}
	}
	uint8_t *elf = NULL;
	if (!rc) {
		elf = calloc(1, total);
		if (!elf)
			rc = -ENOMEM;
	}
	if (!rc) {
		for (uint16_t i = 0; i < phnum; i++)
			if (seg_len[i])
				memcpy(elf + ph[i].p_offset, seg[i], seg_len[i]);
		*out = elf;
		*out_len = total;
	} else if (elf) {
		explicit_bzero(elf, total);
		free(elf);
	}
	for (uint16_t i = 0; i < phnum; i++) {
		if (seg[i]) {
			explicit_bzero(seg[i], seg_len[i]);
			free(seg[i]);
		}
	}
	return rc;
}

#endif /* GF3626_TA_H */
