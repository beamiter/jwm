/* Disposable-runner preflight only: no KMS mode setting and no input. */
#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GLES2/gl2.h>
#include <fcntl.h>
#include <gbm.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
#include <xf86drm.h>

enum { not_vkms = 1, vkms_not_ready = 2, vkms_ready = 0 };

static int probe(const char *path) {
    int fd = open(path, O_RDWR | O_CLOEXEC);
    if (fd < 0)
        return not_vkms;
    drmVersionPtr version = drmGetVersion(fd);
    if (!version || version->name_len != 4 || memcmp(version->name, "vkms", 4)) {
        if (version)
            drmFreeVersion(version);
        close(fd);
        return not_vkms;
    }
    drmFreeVersion(version);
    printf("drm_driver=vkms path=%s\n", path);
    struct gbm_device *gbm = gbm_create_device(fd);
    if (!gbm) {
        fprintf(stderr, "VKMS_GBM_DEVICE_FAILED\n");
        close(fd);
        return vkms_not_ready;
    }
    int result = vkms_not_ready;
    EGLDisplay display = eglGetPlatformDisplay(EGL_PLATFORM_GBM_KHR, gbm, NULL);
    EGLint major = 0, minor = 0;
    if (display == EGL_NO_DISPLAY || !eglInitialize(display, &major, &minor)) {
        fprintf(stderr, "VKMS_GBM_EGL_INIT_FAILED code=0x%x\n", eglGetError());
        goto leave_gbm;
    }
    if (!eglBindAPI(EGL_OPENGL_ES_API))
        goto leave_display;
    const EGLint config_options[] = {
        EGL_SURFACE_TYPE, EGL_WINDOW_BIT,
        EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT,
        EGL_NONE,
    };
    EGLConfig config;
    EGLint count = 0;
    if (!eglChooseConfig(display, config_options, &config, 1, &count) || count < 1)
        goto leave_display;
    const EGLint options[] = { EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE };
    EGLContext context = eglCreateContext(display, config, EGL_NO_CONTEXT, options);
    if (context == EGL_NO_CONTEXT)
        goto leave_display;
    if (eglMakeCurrent(display, EGL_NO_SURFACE, EGL_NO_SURFACE, context)) {
        const char *renderer = (const char *)glGetString(GL_RENDERER);
        printf("egl_gbm=%d.%d gles_renderer=%s\n", major, minor,
               renderer ? renderer : "(none)");
        struct gbm_bo *buffer = gbm_bo_create(gbm, 640, 480, GBM_FORMAT_XRGB8888,
                                              GBM_BO_USE_RENDERING | GBM_BO_USE_SCANOUT);
        if (buffer) {
            printf("vkms_buffer=640x480 pitch=%u\n", gbm_bo_get_stride(buffer));
            gbm_bo_destroy(buffer);
            result = renderer ? vkms_ready : vkms_not_ready;
        } else {
            fprintf(stderr, "VKMS_SCANOUT_BUFFER_FAILED\n");
        }
        eglMakeCurrent(display, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
    } else {
        fprintf(stderr, "VKMS_GLES_CONTEXT_BIND_FAILED code=0x%x\n", eglGetError());
    }
    eglDestroyContext(display, context);
leave_display:
    eglTerminate(display);
leave_gbm:
    gbm_device_destroy(gbm);
    close(fd);
    return result;
}

int main(int argc, char **argv) {
    for (int i = 1; i < argc; ++i) {
        int status = probe(argv[i]);
        if (status != not_vkms)
            return status;
    }
    fprintf(stderr, "NO_DRM_VKMS_CARD\n");
    return vkms_not_ready;
}
