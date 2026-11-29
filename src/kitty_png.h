#ifndef GMUX_KITTY_PNG_H
#define GMUX_KITTY_PNG_H

#include <ghostty/vt/sys.h>
#include "ghostty_bridge.h"
#include <pthread.h>
#include <stdlib.h>

#define WUFFS_IMPLEMENTATION
#define WUFFS_CONFIG__STATIC_FUNCTIONS
#define WUFFS_CONFIG__MODULES
#define WUFFS_CONFIG__MODULE__BASE
#define WUFFS_CONFIG__MODULE__ADLER32
#define WUFFS_CONFIG__MODULE__CRC32
#define WUFFS_CONFIG__MODULE__DEFLATE
#define WUFFS_CONFIG__MODULE__PNG
#define WUFFS_CONFIG__MODULE__ZLIB
#include <gmux/wuffs-v0.4.c>

static bool decode_png(void *userdata, const GhosttyAllocator *allocator,
    const uint8_t *data, size_t len, GhosttySysImage *out) {
    (void)userdata;
    wuffs_png__decoder *decoder = wuffs_png__decoder__alloc();
    if (!decoder) return false;

    bool decoded = false;
    uint8_t *pixels = NULL, *work = NULL;
    size_t pixel_bytes = 0, work_bytes = 0;
    wuffs_base__io_buffer source = wuffs_base__ptr_u8__reader((uint8_t *)data, len, true);
    wuffs_base__image_config config;
    if (wuffs_png__decoder__decode_image_config(decoder, &config, &source).repr) goto done;

    const uint32_t width = wuffs_base__pixel_config__width(&config.pixcfg);
    const uint32_t height = wuffs_base__pixel_config__height(&config.pixcfg);
    if (!width || !height || width > 10000 || height > 10000 ||
        width > GMUX_GRAPHICS_MAX_PIXEL_BYTES / 4 / height) goto done;
    pixel_bytes = (size_t)width * height * 4;
    pixels = ghostty_alloc(allocator, pixel_bytes);
    if (!pixels) goto done;

    const uint64_t work_size = wuffs_png__decoder__workbuf_len(decoder).max_incl;
    if (work_size > SIZE_MAX) goto done;
    work_bytes = (size_t)work_size;
    if (work_bytes && !(work = ghostty_alloc(allocator, work_bytes))) goto done;

    wuffs_base__pixel_config__set(&config.pixcfg, WUFFS_BASE__PIXEL_FORMAT__RGBA_NONPREMUL,
        WUFFS_BASE__PIXEL_SUBSAMPLING__NONE, width, height);
    wuffs_base__pixel_buffer destination;
    if (wuffs_base__pixel_buffer__set_from_slice(&destination, &config.pixcfg,
        wuffs_base__make_slice_u8(pixels, pixel_bytes)).repr) goto done;
    if (wuffs_png__decoder__decode_frame(decoder, &destination, &source,
        WUFFS_BASE__PIXEL_BLEND__SRC, wuffs_base__make_slice_u8(work, work_bytes), NULL).repr) goto done;

    *out = (GhosttySysImage){.width = width, .height = height, .data = pixels, .data_len = pixel_bytes};
    decoded = true;

done:
    if (work) ghostty_free(allocator, work, work_bytes);
    if (pixels && !decoded) ghostty_free(allocator, pixels, pixel_bytes);
    free(decoder);
    return decoded;
}

static GhosttyResult png_init_result;

static void register_decoder(void) {
    png_init_result = ghostty_sys_set(GHOSTTY_SYS_OPT_DECODE_PNG, decode_png);
}

static GhosttyResult gmux_kitty_png_init(void) {
    static pthread_once_t once = PTHREAD_ONCE_INIT;
    if (pthread_once(&once, register_decoder) != 0) return GHOSTTY_INVALID_VALUE;
    return png_init_result;
}

#endif
