/* SPDX-License-Identifier: LGPL-2.1-or-later */
/* Goodix GF3626 (Milan) fingerprint worker for Qualcomm QTEE.
 *
 * Built from the shared gf3626-worker.c with GF3626_QTEE defined: instead of
 * opening a Beanpod session by TA UUID on /dev/tee0, it loads the signed
 * `gfbixi` trusted application (bixi's stock modem partition image/gfbixi.b00
 * ..b08, assembled in memory) through IQSEEComCompatAppLoader and sends the
 * GF_CMD_* commands over QSEEComCompatApp, the same way the stock libgf_ca.so
 * drives it through QSEECom. Power/reset, interrupts and authorization are
 * shared with the Beanpod build. */
#define GF3626_QTEE 1
#include "gf3626-worker.c"
