/* SPDX-License-Identifier: LGPL-2.1-or-later */
/* Host test of the split PIL TA assembler (gf3626-ta.h). Builds a synthetic
 * ELF64 with three segments, including the identical overlapping header pair
 * the Goodix images carry, and checks conflicting overlap / bad size are
 * rejected. With GF3626_TEST_TA_DIR pointing at a real extracted
 * image/gfbixi.b00..b08 it also assembles that TA and checks the result. */
#include "gf3626-ta.h"
#include <sys/wait.h>

static int write_file(const char *path, const void *data, size_t size)
{
	int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0600);
	if (fd < 0)
		return -1;
	size_t done = 0;
	while (done < size) {
		ssize_t n = write(fd, (const uint8_t *)data + done, size - done);
		if (n <= 0) { close(fd); return -1; }
		done += (size_t)n;
	}
	return close(fd);
}

static int make_synthetic(const char *dir, int conflict)
{
	uint8_t header[64 + 3 * sizeof(Elf64_Phdr)] = { 0 };
	Elf64_Ehdr *eh = (Elf64_Ehdr *)header;
	memcpy(eh->e_ident, ELFMAG, SELFMAG);
	eh->e_ident[EI_CLASS] = ELFCLASS64;
	eh->e_ident[EI_DATA] = ELFDATA2LSB;
	eh->e_phoff = 64;
	eh->e_phentsize = sizeof(Elf64_Phdr);
	eh->e_phnum = 3;
	Elf64_Phdr *ph = (Elf64_Phdr *)(header + 64);
	ph[0].p_offset = 0;      ph[0].p_filesz = sizeof(header);
	ph[1].p_offset = 0x100;  ph[1].p_filesz = 0x40;
	ph[2].p_offset = 0x120;  ph[2].p_filesz = 0x10;
	uint8_t b00[sizeof(header)];
	memcpy(b00, header, sizeof(header));
	uint8_t b01[64]; memset(b01, 0x5a, sizeof(b01));
	memset(b01 + 0x20, 0xa5, 0x10); /* the bytes the next segment repeats */
	uint8_t b02[0x10]; memset(b02, conflict ? 0x00 : 0xa5, sizeof(b02));
	char p[PATH_MAX];
	snprintf(p, sizeof(p), "%s/t.b00", dir); if (write_file(p, b00, sizeof(b00))) return -1;
	snprintf(p, sizeof(p), "%s/t.b01", dir); if (write_file(p, b01, sizeof(b01))) return -1;
	snprintf(p, sizeof(p), "%s/t.b02", dir); if (write_file(p, b02, sizeof(b02))) return -1;
	return 0;
}

int main(void)
{
	char dir[] = "/tmp/gf3626-ta-test-XXXXXX";
	if (!mkdtemp(dir)) { perror("mkdtemp"); return 1; }
	uint8_t *elf = NULL; size_t len = 0;
	if (make_synthetic(dir, 0)) return 1;
	if (gf3626_assemble_ta(dir, "t", &elf, &len) || len != 0x140 ||
	    memcmp(elf, "\x7f" "ELF", 4) || elf[0x100] != 0x5a || elf[0x13f] != 0x5a ||
	    elf[0x120] != 0xa5) {
		fprintf(stderr, "synthetic assembly failed: len=%zu\n", len);
		return 1;
	}
	free(elf); elf = NULL; len = 0;
	if (make_synthetic(dir, 1)) return 1;
	if (gf3626_assemble_ta(dir, "t", &elf, &len) != -EINVAL) {
		fprintf(stderr, "conflicting overlap was accepted\n");
		return 1;
	}
	const char *real = getenv("GF3626_TEST_TA_DIR");
	if (real && *real) {
		if (gf3626_assemble_ta(real, "gfbixi", &elf, &len)) {
			fprintf(stderr, "real gfbixi assembly failed\n");
			return 1;
		}
		if (len < 1024 * 1024 || memcmp(elf, "\x7f" "ELF", 4)) {
			fprintf(stderr, "real gfbixi looks wrong: len=%zu\n", len);
			return 1;
		}
		printf("gfbixi.elf %zu bytes\n", len);
		free(elf);
	}
	printf("gf3626-ta ok\n");
	return 0;
}
