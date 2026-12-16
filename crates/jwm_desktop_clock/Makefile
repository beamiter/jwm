PKG_CONFIG ?= pkg-config
CFLAGS ?= -O2
PREFIX ?= /usr/local
PKGS = gtk4 gtk4-x11 icu-i18n x11
LAYER_SHELL := $(shell $(PKG_CONFIG) --exists gtk4-layer-shell-0 && echo yes || echo no)
LAYER_STAMP := .clock-layer-shell-$(LAYER_SHELL)
ifeq ($(LAYER_SHELL),yes)
PKGS += gtk4-layer-shell-0
CPPFLAGS += -DHAVE_LAYER_SHELL
endif

.PHONY: all check install clean
all: jwm-desktop-clock

$(LAYER_STAMP):
	rm -f .clock-layer-shell-yes .clock-layer-shell-no
	touch $@

jwm-desktop-clock: Makefile clock.c desktop.c desktop.h $(LAYER_STAMP)
	$(CC) $(CPPFLAGS) $(CFLAGS) -std=c17 -Wall -Wextra -Werror $(shell $(PKG_CONFIG) --cflags $(PKGS)) clock.c desktop.c $(LDFLAGS) $(shell $(PKG_CONFIG) --libs $(PKGS)) -lm -o $@

check: jwm-desktop-clock
	./jwm-desktop-clock --self-test
	sh ./test-desktop-settings.sh ./jwm-desktop-clock
	./jwm-desktop-clock --desktop-capabilities | grep -Fx "wayland-layer-shell=$(LAYER_SHELL)"

install: jwm-desktop-clock
	install -Dm755 jwm-desktop-clock "$(DESTDIR)$(PREFIX)/bin/jwm-desktop-clock"
	install -Dm644 org.jwm.DesktopClock.desktop "$(DESTDIR)$(PREFIX)/share/applications/org.jwm.DesktopClock.desktop"

clean:
	rm -f jwm-desktop-clock .clock-layer-shell-yes .clock-layer-shell-no
