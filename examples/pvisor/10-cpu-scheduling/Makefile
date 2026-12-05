BPFTOOL ?= bpftool
CLANG ?= clang
BUILD ?= .build
VMLINUX_H ?= $(BUILD)/vmlinux.h
POLICY = ../../../crates/pvisor-cli/sched-ext

.PHONY: all scheduler
all: scheduler $(BUILD)/fair-test

scheduler: $(BUILD)/pvisor-fair $(BUILD)/fair.bpf.o

$(BUILD)/vmlinux.h:
	mkdir -p $(BUILD)
	$(BPFTOOL) btf dump file /sys/kernel/btf/vmlinux format c > $@.tmp
	mv $@.tmp $@

$(BUILD)/fair.bpf.o: $(POLICY)/fair.bpf.c $(VMLINUX_H)
	mkdir -p $(BUILD)
	$(CLANG) -O2 -g -target bpf -mcpu=v3 -I$(dir $(VMLINUX_H)) $(BPF_CPPFLAGS) -c $< -o $@

$(BUILD)/pvisor-fair: $(POLICY)/load.c
	mkdir -p $(BUILD)
	$(CC) -O2 -Wall -Wextra $(CPPFLAGS) $< -o $@ $(LDFLAGS) $(LIBBPF_LDLIBS)

$(BUILD)/fair-test: fair-test.c
	mkdir -p $(BUILD)
	$(CC) -O2 -Wall -Wextra -pthread $< -o $@

LIBBPF_LDLIBS ?= -lbpf
