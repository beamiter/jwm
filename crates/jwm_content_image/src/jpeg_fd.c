#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#define _POSIX_C_SOURCE 200809L
#define _FILE_OFFSET_BITS 64
#include <errno.h>
#include <stdint.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <setjmp.h>
#include <unistd.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <jpeglib.h>


#define CHUNK 65536u
#define CAP_SOURCE (256u * 1024u * 1024u)
#define CAP_HEADER (8u * 1024u * 1024u)
#define CAP_OUTPUT (32u * 1024u * 1024u)
struct rect { unsigned x, y, w, h; unsigned char *out; size_t cap; };

/* The JPEG worker permits only fd 0 metadata via the raw fstat syscall.
 * glibc fstat may instead use pathname-capable newfstatat. Keep the source
 * witness descriptor-only and refuse other architectures without the ABI. */
static int source_stat(int fd, struct stat *out) {
#if (defined(__x86_64__) || defined(__aarch64__)) && defined(SYS_fstat)
    return (int)syscall(SYS_fstat, fd, out);
#else
    (void)fd; (void)out;
    return -1;
#endif
}

int jwm_jpeg_fd_version(int fd, uint64_t length, uint64_t out[7]) {
    struct stat info;
    if (!out || source_stat(fd, &info) || !S_ISREG(info.st_mode)
        || info.st_size < 0 || (uint64_t)info.st_size != length) return 2;
    out[0] = (uint64_t)info.st_dev;
    out[1] = (uint64_t)info.st_ino;
    out[2] = (uint64_t)info.st_size;
    out[3] = (uint64_t)info.st_mtim.tv_sec;
    out[4] = (uint64_t)info.st_mtim.tv_nsec;
    out[5] = (uint64_t)info.st_ctim.tv_sec;
    out[6] = (uint64_t)info.st_ctim.tv_nsec;
    return 0;
}

#if defined(JCS_ALPHA_EXTENSIONS)
struct state {
    struct jpeg_decompress_struct jpeg;
    struct jpeg_error_mgr err;
    struct jpeg_source_mgr src;
    jmp_buf escape;
    int fd, status, in_entropy, ff, eoi, jfif;
    uint64_t length, offset;
    size_t read_bytes;
    unsigned char input[CHUNK];
    unsigned char *row;
    int (*cancel)(const void *);
    const void *token;
};
static void fail(j_common_ptr c) {
    struct state *s=(struct state *)c;
    longjmp(s->escape,1);
}
static void warning(j_common_ptr c,int level) { if(level<0) fail(c); }
static void active(struct state *s) {
    if(s->cancel && s->cancel(s->token)) { s->status=3; fail((j_common_ptr)&s->jpeg); }
}
// Strict incremental version of the existing memory shim's one_scan.
// EOI must be the final byte; no second SOS, other marker or fake EOF.
static void entropy(struct state *s,const unsigned char *p,size_t n,uint64_t first) {
    for(size_t i=0;i<n;) {
        if(s->eoi) fail((j_common_ptr)&s->jpeg);
        if(!s->ff) {
            const unsigned char *m=memchr(p+i,0xff,n-i);
            if(!m) return;
            i=(size_t)(m-p)+1; s->ff=1;
            continue;
        }
        unsigned char code=p[i++];
        if(code==0xff) continue;
        s->ff=0;
        if(code==0xd9) {
            if(first+i!=s->length) fail((j_common_ptr)&s->jpeg);
            s->eoi=1;
        } else if(code!=0 && (code<0xd0 || code>0xd7)) {
            fail((j_common_ptr)&s->jpeg);
        }
    }
}
static void init(j_decompress_ptr c) { (void)c; }
static boolean fill(j_decompress_ptr c) {
    struct state *s=(struct state *)c;
    active(s);
    if(s->offset>=s->length) fail((j_common_ptr)c);
    size_t want=(size_t)(s->length-s->offset);
    if(want>sizeof(s->input)) want=sizeof(s->input);
    if(!s->in_entropy) {
        if(s->offset>=CAP_HEADER) fail((j_common_ptr)c);
        if(want>CAP_HEADER-s->offset) want=(size_t)(CAP_HEADER-s->offset);
    }
    ssize_t count;
    do { count=pread(s->fd,s->input,want,(off_t)s->offset); } while(count<0 && errno==EINTR);
    if(count<=0) fail((j_common_ptr)c);
    if(s->in_entropy) entropy(s,s->input,(size_t)count,s->offset);
    s->offset+=(uint64_t)count;
    s->read_bytes+=(size_t)count;
    c->src->next_input_byte=s->input;
    c->src->bytes_in_buffer=(size_t)count;
    return TRUE;
}
static void skip(j_decompress_ptr c,long n) {
    if(n<=0) return;
    while((unsigned long)n>c->src->bytes_in_buffer) {
        n-=(long)c->src->bytes_in_buffer;
        if(!fill(c)) fail((j_common_ptr)c);
    }
    c->src->next_input_byte+=(size_t)n;
    c->src->bytes_in_buffer-=(size_t)n;
}
static void term(j_decompress_ptr c) { (void)c; }
/* A conservative first admission: one ordinary JFIF APP0 and no other
 * application/comment markers. Reject embedded orientation, ICC, Adobe,
 * XMP and unfamiliar metadata before decoding pixels. Read the very bytes
 * that libjpeg consumes (not a separate pathname or header snapshot). */
static unsigned marker_byte(j_decompress_ptr c) {
    if (!c->src->bytes_in_buffer && !fill(c)) fail((j_common_ptr)c);
    --c->src->bytes_in_buffer;
    return *c->src->next_input_byte++;
}
static boolean unsupported_marker(j_decompress_ptr c) {
    struct state *s = (struct state *)c;
    s->status = 1;
    fail((j_common_ptr)c);
    return FALSE;
}
static boolean ordinary_jfif(j_decompress_ptr c) {
    struct state *s = (struct state *)c;
    if (s->jfif || marker_byte(c) != 0 || marker_byte(c) != 16)
        return unsupported_marker(c);
    unsigned char h[14];
    for (size_t i = 0; i < sizeof(h); ++i) h[i] = (unsigned char)marker_byte(c);
    if (memcmp(h, "JFIF\0", 5) || h[5] != 1 || h[7] > 2 ||
        h[12] != 0 || h[13] != 0)
        return unsupported_marker(c);
    s->jfif = 1;
    c->saw_JFIF_marker = TRUE;
    c->JFIF_major_version = h[5];
    c->JFIF_minor_version = h[6];
    c->density_unit = h[7];
    c->X_density = (UINT16)((unsigned)h[8] * 256 + h[9]);
    c->Y_density = (UINT16)((unsigned)h[10] * 256 + h[11]);
    return TRUE;
}

static int same_version(const struct stat *a,const struct stat *b) {
    return a->st_dev==b->st_dev && a->st_ino==b->st_ino && a->st_size==b->st_size
        && a->st_mtim.tv_sec==b->st_mtim.tv_sec && a->st_mtim.tv_nsec==b->st_mtim.tv_nsec
        && a->st_ctim.tv_sec==b->st_ctim.tv_sec && a->st_ctim.tv_nsec==b->st_ctim.tv_nsec;
}
/* Only invoked inside the owning function's live setjmp frame. */
static int read_header(struct state *s) {
    struct jpeg_decompress_struct *c=&s->jpeg;
    jpeg_create_decompress(c);
    s->src.init_source=init;s->src.fill_input_buffer=fill;s->src.skip_input_data=skip;
    s->src.resync_to_restart=jpeg_resync_to_restart;s->src.term_source=term;c->src=&s->src;
    jpeg_set_marker_processor(c, JPEG_APP0, ordinary_jfif);
    for (int i = 1; i < 16; ++i)
        jpeg_set_marker_processor(c, JPEG_APP0 + i, unsupported_marker);
    jpeg_set_marker_processor(c, JPEG_COM, unsupported_marker);
    if(jpeg_read_header(c,TRUE)!=JPEG_HEADER_OK) return 0;
    if(!c->image_width || !c->image_height || c->image_width>65536 || c->image_height>65536) return 0;
    if(!s->jfif) { s->status=1; return 0; }
    if(c->data_precision!=8 || c->arith_code || c->progressive_mode || jpeg_has_multiple_scans(c)
       || (c->jpeg_color_space!=JCS_GRAYSCALE && c->jpeg_color_space!=JCS_YCbCr && c->jpeg_color_space!=JCS_RGB)) {
        s->status=1;return 0;
    }
    for(int i=0;i<c->comps_in_scan;i++) {
        jpeg_component_info *p=c->cur_comp_info[i];
        if(p->dc_tbl_no<0 || p->dc_tbl_no>=NUM_HUFF_TBLS || p->ac_tbl_no<0 || p->ac_tbl_no>=NUM_HUFF_TBLS
           || !c->dc_huff_tbl_ptrs[p->dc_tbl_no] || !c->ac_huff_tbl_ptrs[p->ac_tbl_no]) return 0;
    }
    return 1;
}
#endif
/* Internal FD bridge; all outputs are caller-owned private storage, invalid on
 * any nonzero return. Format admission is intentionally stricter than ordinary
 * JPEG preview. Worker must still check pathname/version/epoch and exit/seal. */
int jwm_decode_jpeg_fd_rects(int fd,uint64_t length,unsigned width,unsigned height,unsigned den,
                 struct rect *rects,size_t n,int (*cancel)(const void*),const void *token,size_t *read_bytes) {
#if defined(JCS_ALPHA_EXTENSIONS)
    struct stat before,after;
    if(!read_bytes) return 2;
    *read_bytes=0;
    if(!length || length>CAP_SOURCE || !width || !height || width>65536 || height>65536
       || (den!=1 && den!=2 && den!=4 && den!=8) || !n || n>64 || !rects
       || source_stat(fd,&before) || !S_ISREG(before.st_mode) || before.st_size!=(off_t)length) return 2;
    unsigned w=(width+den-1)/den,h=(height+den-1)/den;
    size_t total=0;
    for(size_t i=0;i<n;i++) {
        struct rect *r=rects+i;
        if(!r->out || !r->w || !r->h || r->x>=w || r->y>=h || r->w>w-r->x || r->h>h-r->y
           || r->w>CAP_OUTPUT/4/r->h) return 2;
        size_t count=(size_t)r->w*r->h*4;
        if(r->cap<count || count>CAP_OUTPUT-total) return 2;
        total+=count;
    }
    struct state *s=calloc(1,sizeof(*s));
    if(!s) return 2;
    s->fd=fd;s->length=length;s->status=2;s->cancel=cancel;s->token=token;
    struct jpeg_decompress_struct *c=&s->jpeg;
    c->err=jpeg_std_error(&s->err);
    s->err.error_exit=fail;s->err.emit_message=warning;
    if(setjmp(s->escape)) goto done;
    if (!read_header(s) || c->image_width!=width || c->image_height!=height) goto done;
    s->in_entropy=1;
    entropy(s,c->src->next_input_byte,c->src->bytes_in_buffer,s->offset-c->src->bytes_in_buffer);
    c->scale_num=1;c->scale_denom=den;c->out_color_space=JCS_EXT_RGBA;
    jpeg_calc_output_dimensions(c);
    if(c->output_width!=w || c->output_height!=h || c->out_color_components!=4) goto done;
    s->row=malloc((size_t)w*4);
    if(!s->row || !jpeg_start_decompress(c)) goto done;
    while(c->output_scanline<c->output_height) {
        active(s);unsigned y=c->output_scanline;
        JSAMPROW row=s->row;
        if(jpeg_read_scanlines(c,&row,1)!=1) goto done;
        for(size_t i=0;i<n;i++) {
            struct rect *r=rects+i;
            if(y>=r->y && y-r->y<r->h)
                memcpy(r->out+(size_t)(y-r->y)*r->w*4,s->row+(size_t)r->x*4,(size_t)r->w*4);
        }
    }
    if(!jpeg_finish_decompress(c) || !s->eoi || s->offset!=length || c->src->bytes_in_buffer
       || source_stat(fd,&after) || !same_version(&before,&after)) goto done;
    active(s);s->status=0;
done:
    jpeg_destroy_decompress(c);free(s->row);*read_bytes=s->read_bytes;
    int status=s->status;free(s);return status;
#else
    (void)fd; (void)length; (void)width; (void)height; (void)den;
    (void)rects; (void)n; (void)cancel; (void)token;
    if (read_bytes) *read_bytes = 0;
    return 1;
#endif
}

/* Geometry/codec admission only. Does not prove complete entropy or pixels. */
int jwm_probe_jpeg_fd(int fd,uint64_t length,unsigned *width,unsigned *height,
                     int (*cancel)(const void *),const void *token) {
    if (!width || !height) return 2;
    *width=0; *height=0;
#if defined(JCS_ALPHA_EXTENSIONS)
    struct stat before,after;
    if (!length || length>CAP_SOURCE || source_stat(fd,&before) ||
        !S_ISREG(before.st_mode) || before.st_size!=(off_t)length) return 2;
    struct state *s=calloc(1,sizeof(*s));
    if (!s) return 2;
    s->fd=fd; s->length=length; s->status=2; s->cancel=cancel; s->token=token;
    struct jpeg_decompress_struct *c=&s->jpeg;
    c->err=jpeg_std_error(&s->err);
    s->err.error_exit=fail; s->err.emit_message=warning;
    if (setjmp(s->escape)) goto done;
    if (!read_header(s) || source_stat(fd,&after) || !same_version(&before,&after)) goto done;
    active(s);
    *width=c->image_width; *height=c->image_height; s->status=0;
done:
    jpeg_destroy_decompress(c);
    int status=s->status; free(s); return status;
#else
    (void)fd; (void)length; (void)cancel; (void)token;
    return 1;
#endif
}
