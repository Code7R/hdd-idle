
PREFIX ?= /usr/local
BINDIR ?= $(PREFIX)/sbin
TARGET = target/release/hdd-idle

.PHONY: all build install uninstall clean

all: build

build:
	cargo build --release

install:
	install -Dm755 $(TARGET) $(DESTDIR)$(BINDIR)/hdd-idle
	install -m 644 -D hdd-idle.service $(PREFIX)/lib/systemd/system/hdd-idle.service
	sed -e s,/usr/local,$(PREFIX),g -i $(PREFIX)/lib/systemd/system/hdd-idle.service
	-systemctl daemon-reload
	-systemctl enable hdd-idle
	-systemctl restart hdd-idle
	-systemctl --no-pager status hdd-idle

uninstall:
	rm -f $(DESTDIR)$(BINDIR)/hdd-idle

clean:
	cargo clean
