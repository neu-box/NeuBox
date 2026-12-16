BUILD_FILE := $(lastword $(MAKEFILE_LIST))
PROJECT_DIR := $(abspath $(dir $(BUILD_FILE)))
ROOT := $(abspath $(PROJECT_DIR)/../..)
BUILD_DIR ?= $(PROJECT_DIR)/build
CARGO ?= cargo
CLANG ?= clang
PKG_CONFIG ?= pkg-config
LIBBPF_STATIC_LIB ?=
LIBBPF_CFLAGS := $(shell $(PKG_CONFIG) --cflags libbpf 2>/dev/null)
BPF_OBJECT := $(BUILD_DIR)/device_block.o
BPF_POLICY_TEST := $(BUILD_DIR)/neu-box-sandbox-bpf-policy-test
POLICY := $(PROJECT_DIR)/bpf/device_policy_rules.h

.PHONY: all bpf sandbox test test-bpf check-dependencies format lint clean

all: bpf sandbox

bpf: $(BPF_OBJECT)

check-dependencies:
	@$(PKG_CONFIG) --atleast-version=1.0 libbpf 2>/dev/null || { \
		echo "libbpf >= 1.0 is required (pkg-config module: libbpf)" >&2; \
		exit 1; \
	}

$(BUILD_DIR):
	mkdir -p "$@"

$(BPF_OBJECT): $(PROJECT_DIR)/bpf/device_block.bpf.c $(POLICY) $(BUILD_FILE) | $(BUILD_DIR) check-dependencies
	$(CLANG) $(LIBBPF_CFLAGS) -O2 -g -target bpf -MD -MP \
		-MF "$(BUILD_DIR)/device_block.d" -c "$<" -o "$@"

sandbox: | $(BUILD_DIR) check-dependencies
	LIBBPF_STATIC_LIB="$(LIBBPF_STATIC_LIB)" $(CARGO) build --locked --release \
		--manifest-path "$(ROOT)/Cargo.toml" --target-dir "$(ROOT)/target" --bin neu-box-sandbox
	cp "$(ROOT)/target/release/neu-box-sandbox" "$(BUILD_DIR)/neu-box-sandbox"

# This rootless C++ test includes the same C policy header as the kernel program.
$(BPF_POLICY_TEST): $(PROJECT_DIR)/tests/bpf_policy_test.cpp $(POLICY) $(BUILD_FILE) | $(BUILD_DIR)
	$(CXX) $(CPPFLAGS) $(CXXFLAGS) -std=c++17 -O2 -Wall -Wextra "$<" -o "$@" $(LDFLAGS)

test-bpf: $(BPF_POLICY_TEST)
	"$(BPF_POLICY_TEST)"

test: test-bpf
	$(CARGO) test --locked -p neubox-sandbox

format:
	$(CARGO) fmt -p neubox-sandbox

lint:
	$(CARGO) clippy --locked -p neubox-sandbox --all-targets -- -D warnings

clean:
	$(RM) "$(BPF_OBJECT)" "$(BUILD_DIR)/device_block.d" "$(BPF_POLICY_TEST)" "$(BUILD_DIR)/neu-box-sandbox"

-include $(BUILD_DIR)/device_block.d
