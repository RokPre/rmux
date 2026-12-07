PREFIX ?= /usr/local
BINDIR ?= $(PREFIX)/bin

.PHONY: install test
install:
	@if [ -n "$$SUDO_USER" ]; then \
		sudo -u "$$SUDO_USER" -H sh -c 'PATH="$$HOME/.cargo/bin:$$PATH" cargo build --release'; \
	else \
		cargo build --release; \
	fi
	install -d "$(DESTDIR)$(BINDIR)"
	install -m 755 target/release/rmux "$(DESTDIR)$(BINDIR)/rmux"
	@if [ -n "$$SUDO_USER" ]; then \
		sudo -u "$$SUDO_USER" -H sh -c 'install -d "$$1$$HOME/.local/bin"; install -m 755 "$$2" "$$1$$HOME/.local/bin/rmux"' sh "$(DESTDIR)" "$(CURDIR)/target/release/rmux"; \
	fi

test:
	cargo test
	cargo build
	python3 -m unittest -v tests/test_rmux.py
