/* Strict baseline reduced-IDCT decode. All libjpeg error jumps stay inside C.
 * The caller owns a checked RGBA buffer. Progressive/multi-scan, unusual colour
 * formats and libjpeg implementations without opaque RGBA use the Rust path. */
#include <setjmp.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <jpeglib.h>

#if defined(JCS_ALPHA_EXTENSIONS)
struct decode_state {
    struct jpeg_decompress_struct jpeg;
    struct jpeg_error_mgr errors;
    jmp_buf jump;
};

static void fail(j_common_ptr jpeg) {
    struct decode_state *state = (struct decode_state *)jpeg;
    longjmp(state->jump, 1);
}

/* Only entropy bytes, stuffing and restart markers may follow this SOS.
 * Delegate multi-scan images to zune with its established scan-count limit. */
static int one_scan(const unsigned char *data, size_t size) {
    while (size) {
        const unsigned char *marker = memchr(data, 0xff, size);
        if (!marker) return 0;
        size -= (size_t)(marker - data);
        data = marker;
        while (size && *data == 0xff) { ++data; --size; }
        if (!size) return 0;
        unsigned char code = *data++;
        --size;
        if (code == 0xd9) return size == 0;
        if (code != 0 && (code < 0xd0 || code > 0xd7)) return 0;
    }
    return 0;
}

static void check_warning(j_common_ptr jpeg, int level) {
    if (level < 0) fail(jpeg);
}
#endif

/* 0 success, 1 delegate format, 2 invalid JPEG, 3 cancelled. */
int jwm_decode_scaled_jpeg(const unsigned char *bytes, size_t length,
                           unsigned int width, unsigned int height,
                           unsigned int denominator, unsigned char *rgba,
                           size_t capacity, int (*cancelled)(const void *),
                           const void *token) {
#if defined(JCS_ALPHA_EXTENSIONS)
    struct decode_state *state = calloc(1, sizeof(*state));
    if (!state) return 2;
    struct jpeg_decompress_struct *jpeg = &state->jpeg;
    jpeg->err = jpeg_std_error(&state->errors);
    state->errors.error_exit = fail;
    state->errors.emit_message = check_warning;
    if (setjmp(state->jump)) {
        jpeg_destroy_decompress(jpeg);
        free(state);
        return 2;
    }
    jpeg_create_decompress(jpeg);
    jpeg_mem_src(jpeg, bytes, (unsigned long)length);
    int status = 2;
    if (jpeg_read_header(jpeg, TRUE) != JPEG_HEADER_OK) goto done;
    if (jpeg->image_width != width || jpeg->image_height != height) goto done;
    if (jpeg->data_precision != 8 || jpeg->arith_code || jpeg->progressive_mode ||
        jpeg_has_multiple_scans(jpeg) ||
        (jpeg->jpeg_color_space != JCS_GRAYSCALE && jpeg->jpeg_color_space != JCS_YCbCr &&
         jpeg->jpeg_color_space != JCS_RGB)) {
        status = 1;
        goto done;
    }
    if (!one_scan(jpeg->src->next_input_byte, jpeg->src->bytes_in_buffer)) {
        status = 1;
        goto done;
    }
    for (int i = 0; i < jpeg->comps_in_scan; ++i) {
        jpeg_component_info *component = jpeg->cur_comp_info[i];
        /* Do not let a decoder supply implicit default MJPEG Huffman tables. */
        if (!jpeg->dc_huff_tbl_ptrs[component->dc_tbl_no] ||
            !jpeg->ac_huff_tbl_ptrs[component->ac_tbl_no]) goto done;
    }
    jpeg->scale_num = 1;
    jpeg->scale_denom = denominator;
    jpeg->out_color_space = JCS_EXT_RGBA;
    jpeg_calc_output_dimensions(jpeg);
    size_t stride = (size_t)jpeg->output_width * 4;
    if (!stride || jpeg->output_height > capacity / stride ||
        jpeg->output_width != (width + denominator - 1) / denominator ||
        jpeg->output_height != (height + denominator - 1) / denominator ||
        jpeg->out_color_components != 4) goto done;
    if (!jpeg_start_decompress(jpeg)) goto done;
    while (jpeg->output_scanline < jpeg->output_height) {
        if (cancelled(token)) {
            status = 3;
            goto done;
        }
        JSAMPROW row = rgba + stride * jpeg->output_scanline;
        if (jpeg_read_scanlines(jpeg, &row, 1) != 1) goto done;
    }
    if (jpeg_finish_decompress(jpeg)) status = 0;
done:
    jpeg_destroy_decompress(jpeg);
    free(state);
    return status;
#else
    (void)bytes; (void)length; (void)width; (void)height; (void)denominator;
    (void)rgba; (void)capacity; (void)cancelled; (void)token;
    return 1;
#endif
}
