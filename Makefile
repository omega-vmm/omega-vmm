.DEFAULT_GOAL := help
MACOS := $(filter Darwin,$(shell uname))

help: ## List targets
	@grep -hE '^[a-z0-9-]+:.*## ' $(MAKEFILE_LIST) | awk -F':.*## ' '{printf "  %-12s %s\n", $$1, $$2}'

lint: ## rustfmt and clippy; on macOS, also of what is only for Linux
	cargo fmt --all --check
	cargo fmt --manifest-path fuzz/Cargo.toml --check
	cargo clippy --all-targets -- -D warnings
	$(if $(MACOS),cargo clippy --all-targets --target aarch64-unknown-linux-musl -- -D warnings)
	$(if $(MACOS),cargo clippy --all-targets --target x86_64-unknown-linux-musl -- -D warnings)

test: ## Unit, PCI Express hierarchy and virtio conformance tests (no VM)
	cargo test

# cargo-fuzz's sanitizer needs unstable flags of the pinned compiler.
fuzz: ## Fuzz what a guest or a linked device controls, FUZZ_SECONDS (60) a target; needs cargo-fuzz
	for t in link pci virtio vtd; do \
		RUSTC_BOOTSTRAP=1 cargo fuzz run $$t -- -max_total_time=$(or $(FUZZ_SECONDS),60) \
			-max_len=8192 -timeout=10 -malloc_limit_mb=600 || exit 1; \
	done

prove: ## Prove the TLP, ATS and configuration space code with Kani; needs cargo-kani
	cargo kani -p pcie-link -p vmm-pci

# macOS lets only a program with the entitlement use Hypervisor.framework.
vmm: ## Build omega-vmm, omega-remote and the e2e runner
	cargo build --release -p omega-vmm -p vmm-api -p e2e-runner
	$(if $(MACOS),codesign --sign - --force --entitlements vmm/omega-vmm/omega-vmm.entitlements target/release/omega-vmm)

fetch:
	tools/fetch.sh vm

fetch-ubuntu:
	tools/fetch.sh ubuntu

guest: fetch ## The guest image build/guest.cpio, with the e2e tests
	tools/mkinitramfs.sh build/guest.cpio

e2e: vmm guest ## Test CPU topology and NUMA, the VMM's virtio devices, the date, metrics, shutdown, reboot, SIGTERM and refusals
	target/release/e2e topology
	target/release/e2e virtio
	target/release/e2e clock
	target/release/e2e power
	target/release/e2e reboot
	target/release/e2e stop
	target/release/e2e refuse

nested-e2e: vmm guest ## Test guests of a guest, with a device passed through; the host must allow nesting: a Mac from M3 on does
	tools/mknested.sh build/nested.cpio
	target/release/e2e nested

bench: vmm guest ## Measure the VMM's virtio devices, beside those of the omega-vmm at BASE
	$(if $(MACOS),,TMPDIR=/dev/shm) target/release/e2e bench $(if $(BASE),--base $(BASE))

ubuntu: vmm fetch-ubuntu ## Boot Ubuntu's cloud image from virtio-blk and give its console (examples/ubuntu.sh)
	examples/ubuntu.sh

ubuntu-e2e: vmm fetch-ubuntu ## Boot Ubuntu's cloud image from virtio-blk; cloud-init checks its root and kernel
	target/release/e2e ubuntu

nvidia: fetch ## NVIDIA's driver for the guest, build/nvidia.cpio, to load after the guest image
	tools/fetch.sh nvidia
	tools/mknvidia.sh build/nvidia.cpio

vfio-e2e: vmm guest nvidia ## Test the host GPU at DEVICE, bound by tools/vfio-bind.sh, through NVIDIA's driver
	$(if $(DEVICE),,$(error DEVICE=DOMAIN:BUS:DEVICE.FUNCTION is required))
	target/release/e2e vfio $(DEVICE)

check: lint test e2e ## Lint, test and e2e

clean: ## Remove build outputs (keeps downloads)
	cargo clean

distclean: clean ## Also remove build/; keeps the download cache
	rm -rf build

.PHONY: help lint test fuzz prove vmm fetch fetch-ubuntu guest e2e nested-e2e bench ubuntu ubuntu-e2e nvidia vfio-e2e check clean distclean
