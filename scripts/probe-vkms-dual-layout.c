/* Request exactly position and scale on the two isolated native VKMS outputs. */
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <wayland-client.h>
#include "output-client.h"

struct head_state {
    struct zwlr_output_head_v1 *proxy;
    char name[64];
    bool enabled, valid;
};

struct fixture {
    struct zwlr_output_manager_v1 *manager;
    struct head_state heads[2];
    uint32_t serial;
    int count, result;
    bool ready, invalid;
};

static int ignore_events(const void *unused, void *target, uint32_t opcode,
                         const struct wl_message *message, union wl_argument *args) {
    (void)unused; (void)target; (void)opcode; (void)message; (void)args;
    return 0;
}
static int head_events(const void *unused, void *target, uint32_t opcode,
                       const struct wl_message *message, union wl_argument *args) {
    (void)unused; (void)opcode;
    struct head_state *h = wl_proxy_get_user_data(target);
    if (!strcmp(message->name, "name")) {
        if (!args[0].s || strlen(args[0].s) >= sizeof(h->name)) return -1;
        memcpy(h->name, args[0].s, strlen(args[0].s) + 1);
    } else if (!strcmp(message->name, "enabled"))
        h->enabled = args[0].i != 0;
    else if (!strcmp(message->name, "mode"))
        wl_proxy_add_dispatcher((struct wl_proxy *)args[0].o, ignore_events, NULL, NULL);
    else if (!strcmp(message->name, "finished"))
        h->valid = false;
    return 0;
}

static void head(void *ctx, struct zwlr_output_manager_v1 *mgr,
                 struct zwlr_output_head_v1 *h) {
    (void)mgr;
    struct fixture *f = ctx;
    if (f->count < 2) {
        struct head_state *slot = &f->heads[f->count++];
        slot->proxy = h;
        slot->valid = true;
        wl_proxy_add_dispatcher((struct wl_proxy *)h, head_events, NULL, slot);
    } else {
        f->invalid = true;
        wl_proxy_add_dispatcher((struct wl_proxy *)h, ignore_events, NULL, NULL);
    }
}
static void done(void *ctx, struct zwlr_output_manager_v1 *mgr, uint32_t serial) {
    (void)mgr;
    struct fixture *f = ctx;
    f->ready = true;
    f->serial = serial;
}
static void finished(void *ctx, struct zwlr_output_manager_v1 *mgr) {
    (void)mgr;
    ((struct fixture *)ctx)->invalid = true;
}
static const struct zwlr_output_manager_v1_listener manager = {head, done, finished};

static void global(void *ctx, struct wl_registry *reg, uint32_t name,
                   const char *interface, uint32_t version) {
    struct fixture *f = ctx;
    if (version < 1 || strcmp(interface, zwlr_output_manager_v1_interface.name)) return;
    if (f->manager) { f->invalid = true; return; }
    f->manager = wl_registry_bind(reg, name, &zwlr_output_manager_v1_interface, 1);
    zwlr_output_manager_v1_add_listener(f->manager, &manager, f);
}
static void removed(void *ctx, struct wl_registry *reg, uint32_t name) {
    (void)ctx; (void)reg; (void)name;
}
static const struct wl_registry_listener registry = {global, removed};
static void succeeded(void *ctx, struct zwlr_output_configuration_v1 *c) {
    (void)c;
    ((struct fixture *)ctx)->result = 1;
}
static void failed(void *ctx, struct zwlr_output_configuration_v1 *c) {
    (void)c;
    ((struct fixture *)ctx)->result = -1;
}
static const struct zwlr_output_configuration_v1_listener cfg_listener = {succeeded, failed, failed};

static bool virtual_name(const char *name) {
    return !strncmp(name, "Virtual-", 8) && name[8] &&
        strspn(name + 8, "0123456789") == strlen(name + 8);
}

int main(int argc, char **argv) {
    if (argc != 3 || !virtual_name(argv[1]) || !virtual_name(argv[2]) ||
        !strcmp(argv[1], argv[2])) return 2;
    struct fixture f = {0};
    struct wl_display *display = wl_display_connect(NULL);
    if (!display) return 1;
    struct wl_registry *reg = wl_display_get_registry(display);
    wl_registry_add_listener(reg, &registry, &f);
    if (wl_display_roundtrip(display) < 0 || wl_display_roundtrip(display) < 0 ||
        !f.manager || !f.ready || f.invalid || f.count != 2) return 1;
    struct head_state *ordered[2] = {NULL, NULL};
    for (int i = 0; i < 2; ++i) {
        struct head_state *slot = &f.heads[i];
        if (!slot->valid || !slot->enabled) return 1;
        for (int j = 0; j < 2; ++j)
            if (!strcmp(slot->name, argv[j + 1])) ordered[j] = slot;
    }
    if (!ordered[0] || !ordered[1]) return 1;
    struct zwlr_output_configuration_v1 *cfg =
        zwlr_output_manager_v1_create_configuration(f.manager, f.serial);
    zwlr_output_configuration_v1_add_listener(cfg, &cfg_listener, &f);
    for (int i = 0; i < 2; ++i) {
        struct zwlr_output_configuration_head_v1 *h =
            zwlr_output_configuration_v1_enable_head(cfg, ordered[i]->proxy);
        zwlr_output_configuration_head_v1_set_position(h, i * 1024, 0);
        zwlr_output_configuration_head_v1_set_scale(h, wl_fixed_from_double(i ? 1.5 : 1.0));
    }
    zwlr_output_configuration_v1_apply(cfg);
    while (!f.result && !f.invalid) {
        if (wl_display_dispatch(display) < 0) return 1;
    }
    printf("position-and-scale protocol result: [%s, %s] result=%d\n", argv[1], argv[2], f.result);
    wl_display_disconnect(display);
    return f.result == 1 && !f.invalid ? 0 : 1;
}
